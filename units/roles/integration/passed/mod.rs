//! hgl-ai#8155: the journal keeps the release pass of a head, and each later Ready there goes
//! out with it.
use super::busy::{again, sendback};
use super::main_moved::said;
use super::prepared::accept;
use super::*;

const RUN: &str = "20261218-164000-5d3e7a";
const UNREAD: &str = "rules unavailable";

/// A turn that asks for a Ready build, and the request that brings its pass.
struct Passed {
    f: Fixture,
    first: Value,
    build: Value,
    pass: Value,
}

/// The agent's Ready with other words, and no change of a file.
fn reword(flags: &str) -> String {
    format!(
        "hgl-ai note send --kind ready --headline Clearer. {flags} --body 'Other words.' --json >../../../ack"
    )
}

fn passed() -> Passed {
    let f = Fixture::new();
    f.shared(&[("theirs", "0\n")]);
    let first = f.turn(&assign());
    let build = find(&first, "req.builder.run").unwrap()["body"]["id"].clone();
    let pass = f.ready_pass(&first["handoff"], &build);
    Passed {
        f,
        first,
        build,
        pass,
    }
}

/// The builder has no record, and the rules are not read.
fn unread(bridge: &std::net::TcpListener, pass: bool) {
    assert!(prepared::serve(bridge, prepared::accept).is_some());
    if pass {
        relay::Taken::next(bridge).answer(r#"{"ok":{"missing":true}}"#);
    }
    no_rules(relay::Taken::next(bridge));
}

/// The tester and the builder have no record of the kept pass, which says nothing against it.
fn stands(bridge: &std::net::TcpListener) {
    for of in ["doc.tester.run.", "doc.builder.build."] {
        let read = relay::Taken::next(bridge);
        let name = read.1["read"]["doc"].as_str().unwrap();
        assert!(name.starts_with(of), "{name}");
        read.answer(r#"{"ok":{"missing":true}}"#);
    }
}

fn no_rules(read: relay::Taken) {
    assert_eq!(read.1["read"], json!({"doc":"doc.rules"}));
    read.answer(&json!({"error":UNREAD}).to_string());
}

/// Rules that choose the reviewers by the risk. `state` answers the read of the task's labels.
fn labelled_rules(bridge: &std::net::TcpListener, state: &Value) {
    let rules = relay::Taken::next(bridge);
    assert_eq!(rules.1["read"], json!({"doc":"doc.rules"}));
    let rule = |when: Value, role: &str| json!({"when":when,"path":[{"stage":[{"id":role}]}]});
    let value = json!({
        "accounts":{"small":{"host":"host-a","runtime":"codex"},
            "large":{"host":"host-b","runtime":"codex"}},
        "mix":[{"role":"review","class":"complex","models":[{"accounts":["small","large"]}]}],
        "review":{"rule":[rule(json!({"risk":["sensitive"]}), "review"),
            rule(json!({}), "review")]}
    });
    rules.answer(&json!({"ok":{"revision":7,"value":value}}).to_string());
    let read = relay::Taken::next(bridge);
    assert_eq!(read.1["read"], json!({"doc":"doc.state.task.demo.12"}));
    read.answer(&state.to_string());
}

impl Passed {
    /// The bound turn `req` with rules that the change fits. `pass`: it asks for the build's
    /// record too.
    fn recovered(&self, req: &Value, pass: bool) -> Value {
        self.played(req, |bridge| {
            assert!(prepared::serve(bridge, prepared::accept).is_some());
            if pass {
                relay::Taken::next(bridge).answer(r#"{"ok":{"missing":true}}"#);
            }
            review_rules(bridge, "host-a");
            if !pass {
                stands(bridge);
            }
        })
    }
    /// The bound turn `req`, for which `bridge` answers each request of the role.
    fn played(&self, req: &Value, bridge: impl FnOnce(&std::net::TcpListener)) -> Value {
        for fifo in ["held", "go"] {
            // Of the turn before it.
            let _ = fs::remove_file(self.f.root.join(fifo));
        }
        let waits = |_| panic!("the agent waited for the test");
        self.f.while_held_with(req, &prepared::ARGS, bridge, waits)
    }
    /// The turn of a model with a kept pass, whose rules cannot be read at its start or its end.
    fn away(&self, req: &Value) -> Value {
        self.played(req, |bridge| {
            stands(bridge);
            no_rules(relay::Taken::next(bridge));
            assert!(prepared::serve(bridge, prepared::accept).is_some());
            stands(bridge);
            no_rules(relay::Taken::next(bridge));
        })
    }
    fn journal(&self) -> Value {
        read(self.f.src.parent().unwrap().join("work.json"))
    }
    /// The pass comes while the rules cannot be read.
    fn put_off(&self) {
        let r = self.played(&self.pass, |bridge| unread(bridge, true));
        self.kept(&r);
    }
    /// The turn ended well, and its Ready waits in the journal with the reason.
    fn kept(&self, r: &Value) {
        assert_eq!(r["outcome"], "clean", "{r}");
        assert!(r["why"].as_str().unwrap().contains(UNREAD), "{r}");
        assert!(r.get("failure").is_none(), "{r}");
        for kind in ["evt.roles.ready", "req.builder.run"] {
            assert!(find(r, kind).is_none(), "{r}");
        }
        let kept = &self.journal()["pass"];
        assert_eq!(kept["head"], self.f.head());
        assert_eq!((&kept["run"], &kept["build"]), (&json!(RUN), &self.build));
        assert!(kept["unsent"].as_str().unwrap().contains(UNREAD), "{kept}");
    }
    /// The Ready went out with the pass and no build. Gives its body.
    fn sent<'a>(&self, r: &'a Value) -> &'a Value {
        assert_eq!(r["outcome"], "clean", "{r}");
        assert!(find(r, "req.builder.run").is_none(), "{r}");
        let ready = find(r, "evt.roles.ready").unwrap_or_else(|| panic!("{r}"));
        assert_eq!(ready["about"]["head"], self.f.head());
        let body = &ready["body"];
        assert_eq!(body["tested"], json!({"run":RUN,"build":self.build}));
        let text = body["text"].as_str().unwrap();
        assert!(text.contains(&format!("Test run {RUN} (pass)")), "{text}");
        assert!(self.journal()["pass"].get("unsent").is_none());
        body
    }
    fn runs(&self) -> usize {
        self.f.run.runs().len()
    }
}

#[test]
fn a_pass_whose_rules_cannot_be_read_ends_clean_and_sends_its_ready_later() {
    let p = passed();
    p.put_off();
    // The order comes again, first while the rules are still away.
    let order = again(&assign(), 3);
    let r = p.played(&order, |bridge| unread(bridge, false));
    p.kept(&r);
    let r = p.recovered(&again(&assign(), 4), false);
    let body = p.sent(&r);
    assert_eq!(body["headline"], "Sooner.");
    assert!(body["text"].as_str().unwrap().contains(SAID));
    assert_eq!(p.runs(), 1);

    // It went out, so the same order is work for the model again.
    p.f.turn(&again(&assign(), 5));
    assert_eq!(p.runs(), 2);
}

#[test]
fn the_same_pass_sends_the_ready_that_it_could_not() {
    let p = passed();
    p.put_off();
    let r = p.recovered(&p.pass, true);
    let body = p.sent(&r);
    assert_eq!(body["headline"], "Sooner.");
    assert!(body["text"].as_str().unwrap().contains(SAID));
    assert_eq!(p.runs(), 1);
}

#[test]
fn a_ready_that_waited_is_refused_for_its_size_and_waits_no_more() {
    let p = passed();
    p.put_off();
    p.f.host_file("[roles]\n[seat-codex]\nmax_prompt_chars = 10\n");
    let r = p.played(&again(&assign(), 3), |bridge| {
        assert!(prepared::serve(bridge, prepared::accept).is_some());
        review_rules(bridge, "host-a");
    });
    refused_ready(&p.f, &r, "10 characters");
    assert!(p.journal()["pass"].get("unsent").is_none());
    p.f.turn(&again(&assign(), 4));
    assert_eq!(p.runs(), 2);
}

/// As an operator's word brings a new order after the turn that sent nothing.
#[test]
fn a_new_order_keeps_the_passed_head_and_its_ready_needs_no_build() {
    let p = passed();
    p.put_off();
    p.f.land(&[("theirs", "1\n")]);
    let head = p.f.head();
    p.f.model(&reword(""));
    let mut order = again(&assign(), 3);
    order["notes"][0]["note"]["body"]["text"] = json!("Send the Ready again.");
    let r = p.f.turn(&order);
    assert_eq!(p.f.head(), head);
    assert_eq!(p.sent(&r)["headline"], "Clearer.");
    let prompt = fs::read_to_string(p.f.root.join("prompt")).unwrap();
    assert!(
        prompt.contains("has not gone out") && prompt.contains(UNREAD),
        "{prompt}"
    );
}

#[test]
fn other_words_at_a_passed_head_go_out_at_once_with_the_pass() {
    let p = passed();
    p.sent(&p.f.turn(&p.pass));
    p.f.land(&[("theirs", "1\n")]);
    p.f.model(&reword(""));
    let mut req = said();
    req["turn_id"] = json!("20261219T120000Z-host-a-impl-demo-12-1-3");
    req["notes"][0]["note"]["env"]["about"]["pr"] = json!(40);
    let r = p.f.turn(&req);
    let body = p.sent(&r);
    assert_eq!(body["headline"], "Clearer.");
    let text = body["text"].as_str().unwrap();
    assert!(
        text.contains("Other words.") && !text.contains(SAID),
        "{text}"
    );
    assert_eq!(find(&r, "evt.roles.ready").unwrap()["about"]["pr"], 40);
    assert_eq!(r["round_end"]["head"], p.first["round_end"]["head"]);

    // The limits are checked for it too. No later turn has this request, so it is refused.
    p.f.model(&reword("").replace("Clearer.", "Newest."));
    let before = p.journal();
    let r = p.away(&req);
    refused_ready(&p.f, &r, UNREAD);
    refused_ready(&p.f, &r, "the request of this turn cannot send it later");
    // Its words are not in the journal, and no Ready waits. So an override has those before.
    let after = p.journal();
    for kept in ["ready", "headline", "pass"] {
        assert_eq!(after[kept], before[kept], "{kept}");
    }
    assert!(after["pass"]["run"] == RUN && after["pass"].get("unsent").is_none());
    p.f.pull(&p.f.head());
    let r = p.f.turn(&p.f.overrides());
    let body = &find(&r, "evt.roles.ready").unwrap_or_else(|| panic!("{r}"))["body"];
    assert_eq!(body["headline"], "Clearer.");
    let text = body["text"].as_str().unwrap();
    assert!(text.contains("Other words."), "{text}");
}

#[test]
fn the_new_words_of_an_order_wait_with_the_pass() {
    let p = passed();
    p.sent(&p.f.turn(&p.pass));
    p.f.model(&reword(""));
    p.kept(&p.away(&again(&assign(), 3)));
    assert!(p.journal().get("unsent").is_none());
    assert_eq!(p.runs(), 2);
    let r = p.f.turn(&again(&assign(), 4));
    assert_eq!(p.sent(&r)["headline"], "Clearer.");
    assert_eq!(p.runs(), 2);
}

#[test]
fn a_ready_without_a_pass_for_it_asks_for_a_build() {
    // A new head, another platform, a journal with the text alone, and a pass that a later
    // failure at the head took the place of.
    for case in 0..4 {
        let p = passed();
        p.sent(&p.f.turn(&p.pass));
        let mut req = said();
        p.f.model(&reword(""));
        match case {
            0 => p.f.model(&format!("echo more >>ours; {}", reword(""))),
            1 => p.f.model(&reword("--platform macos")),
            2 => {
                let mut older = p.journal();
                older.as_object_mut().unwrap().remove("pass").unwrap();
                assert!(older["passed"][1].as_str().unwrap().contains(RUN));
                let path = p.f.src.parent().unwrap().join("work.json");
                fs::write(path, older.to_string()).unwrap();
            }
            _ => {
                req = p.pass.clone();
                let body = &mut req["notes"][0]["note"]["body"];
                body["status"] = json!("fail");
                body["tests"]["failed"] = json!(1);
            }
        }
        req["turn_id"] = json!("20261219T120000Z-host-a-impl-demo-12-1-3");
        let r = p.f.turn(&req);
        assert_eq!(r["outcome"], "clean", "{case}: {r}");
        assert!(find(&r, "evt.roles.ready").is_none(), "{case}: {r}");
        let build = find(&r, "req.builder.run").unwrap_or_else(|| panic!("{case}: {r}"));
        assert_eq!(build["body"]["head"], p.f.head());
        assert_eq!(build["body"]["purpose"], "ready");
    }
}

const GONE: &str = r#"{"replaced":{"by":"20261219-100000-5d3e7b","override":"evt-fresh"}}"#;

impl Passed {
    /// The name of the record of the run or of the build, below the fixture's root.
    fn record(&self, run: bool) -> String {
        fs::create_dir_all(self.f.root.join("records")).unwrap();
        match run {
            true => format!("records/doc.tester.run.{RUN}"),
            false => format!("records/doc.builder.build.{}", self.build.as_str().unwrap()),
        }
    }
    /// The Ready asked for a build, and the pass is out of the journal.
    fn rebuilt(&self, r: &Value) {
        assert_eq!(r["outcome"], "clean", "{r}");
        assert!(find(r, "evt.roles.ready").is_none(), "{r}");
        let build = find(r, "req.builder.run").unwrap_or_else(|| panic!("{r}"));
        assert_eq!(build["body"]["head"], self.f.head());
        assert_ne!(build["body"]["id"], self.build);
        assert!(self.journal().get("pass").is_none());
    }
}

/// hgl-ai#8336: the tester's `fresh` takes back what a run said, and so the coordinator
/// refuses it as proof.
#[test]
fn a_ready_never_goes_out_with_a_run_or_a_build_that_was_replaced() {
    for run in [true, false] {
        for while_it_works in [false, true] {
            let p = passed();
            p.sent(&p.f.turn(&p.pass));
            let record = p.record(run);
            if while_it_works {
                p.f.model(&format!("echo '{GONE}' >../../../{record}; {}", reword("")));
            } else {
                fs::write(p.f.root.join(&record), GONE).unwrap();
                p.f.model(&reword(""));
            }
            let mut req = said();
            req["turn_id"] = json!("20261219T120000Z-host-a-impl-demo-12-1-3");
            p.rebuilt(&p.f.bound(&req, accept).0);
        }
    }
}

/// hgl-ai#8786: a build reusing a source fenced for another ask still stands; one fenced for
/// the same ask is dropped.
#[test]
fn a_ready_keeps_a_pass_whose_build_reuses_a_source_fenced_for_another_ask() {
    const MAKER: &str = "20261218-161000-5d3e7d";
    const NEW: &str = "20261219-100000-5d3e7b";
    const OTHER_RUN: &str = "20261218-163500-5d3e70";

    let p = passed();
    p.sent(&p.f.turn(&p.pass));
    let build_id = p.build.as_str().unwrap();
    let build_path = p.f.root.join(p.record(false));
    let maker_path = p.f.root.join(format!("records/doc.builder.build.{MAKER}"));
    let ask =
        |env: &str, body: &str| json!({"request": {"env": {"id": env}, "body": {"id": body}}});
    fs::write(
        &build_path,
        json!({
            "reused": {"from": MAKER},
            "asked": ask("ask-b", build_id),
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &maker_path,
        json!({
            "asked": ask("ask-a", MAKER),
            "replaced": {"by": NEW, "ready_run": OTHER_RUN},
        })
        .to_string(),
    )
    .unwrap();
    p.f.model(&reword(""));
    let mut req = said();
    req["turn_id"] = json!("20261219T120000Z-host-a-impl-demo-12-1-3");
    p.sent(&p.f.bound(&req, accept).0);

    // Same-ask fence drops the pass and asks for a new build.
    fs::write(
        &maker_path,
        json!({
            "asked": ask("ask-b", build_id),
            "replaced": {"by": NEW, "ready_run": OTHER_RUN},
        })
        .to_string(),
    )
    .unwrap();
    req["turn_id"] = json!("20261219T120000Z-host-a-impl-demo-12-1-4");
    p.rebuilt(&p.f.bound(&req, accept).0);
}

#[test]
fn a_ready_that_waits_with_a_replaced_run_goes_to_the_model() {
    let p = passed();
    p.put_off();
    let _ = fs::remove_file(p.f.root.join("before"));
    fs::write(p.f.root.join(p.record(true)), GONE).unwrap();
    p.f.model(&reword(""));
    p.rebuilt(&p.f.bound(&again(&assign(), 3), accept).0);
    assert_eq!(p.runs(), 2);
}

#[test]
fn a_ready_waits_while_the_record_of_its_run_cannot_be_read() {
    let p = passed();
    p.put_off();
    let unread = |bridge: &std::net::TcpListener| {
        let read = relay::Taken::next(bridge);
        assert_eq!(read.1["read"]["doc"], format!("doc.tester.run.{RUN}"));
        read.answer(&json!({"error":UNREAD}).to_string());
    };
    let r = p.played(&again(&assign(), 3), |bridge| {
        unread(bridge);
        assert!(prepared::serve(bridge, accept).is_some());
        review_rules(bridge, "host-a");
        unread(bridge);
    });
    p.kept(&r);
    let r = p.recovered(&again(&assign(), 4), false);
    assert_eq!(p.sent(&r)["headline"], "Sooner.");
    assert_eq!(p.runs(), 1);
}

/// A Ready of a turn that could not commit, as `busy` has it, where only its words were new.
#[test]
fn a_ready_kept_for_its_build_goes_out_with_the_pass_of_its_head() {
    for has_pass in [true, false] {
        let p = passed();
        if has_pass {
            p.sent(&p.f.turn(&p.pass));
        }
        let keep = || {
            let mut journal = p.journal();
            journal["unsent"] = json!({"order":journal["order"],"build":{"unit":null,"os":null},
                "said":{"headline":"Clearer.","text":"Other words."}});
            let path = p.f.src.parent().unwrap().join("work.json");
            fs::write(path, journal.to_string()).unwrap();
        };
        keep();
        if has_pass {
            let order = again(&assign(), 3);
            let r = p.played(&order, |bridge| unread(bridge, false));
            p.kept(&r);
            assert!(p.journal().get("unsent").is_none());
            let r = p.f.turn(&again(&assign(), 4));
            assert_eq!(p.sent(&r)["headline"], "Clearer.");
            keep();
        }
        let r = p.f.turn(&again(&assign(), 5));
        if has_pass {
            assert_eq!(p.sent(&r)["headline"], "Clearer.");
        } else {
            assert_eq!(r["outcome"], "clean", "{r}");
            assert!(find(&r, "req.builder.run").is_some(), "{r}");
            assert!(find(&r, "evt.roles.ready").is_none(), "{r}");
        }
        assert!(p.journal().get("unsent").is_none());
        assert_eq!(p.runs(), 1);
    }
}

/// The order of the Ready is not the newest one once another writer began.
#[test]
fn another_order_at_the_head_is_never_answered_by_the_ready_that_waits() {
    for other in [sendback(), assign()] {
        let p = passed();
        p.put_off();
        let mut other = again(&other, 3);
        other["notes"][0]["note"]["body"]["text"] = json!("Settle the finding.");
        // Its first turn fails before the model has read anything.
        script(&p.f.root.join("bin/seat-claude"), "exit 1");
        assert_eq!(p.f.turn(&other)["outcome"], "failed");
        assert_eq!(p.runs(), 1);

        p.f.model("true");
        let r = p.f.turn(&again(&other, 4));
        assert!(find(&r, "evt.roles.ready").is_none(), "{r}");
        assert_eq!(p.runs(), 2);
        let prompt = fs::read_to_string(p.f.root.join("prompt")).unwrap();
        assert!(prompt.contains("Settle the finding."), "{prompt}");
        // Nor by the first order, whose place the other one took.
        p.f.turn(&again(&assign(), 5));
        assert_eq!(p.runs(), 3);

        // The author can still use the pass.
        p.f.model(&reword(""));
        let r = p.f.turn(&again(&other, 6));
        assert_eq!(p.sent(&r)["headline"], "Clearer.");
    }
}

#[test]
fn a_pass_waits_where_the_labels_that_the_rules_need_are_not_known() {
    for state in [
        json!({"ok":{"missing":true}}),
        json!({"ok":{"revision":3,"value":{"repo":"demo","issue":12,"folded":{}}}}),
    ] {
        let p = passed();
        let r = p.played(&p.pass, |bridge| {
            assert!(prepared::serve(bridge, prepared::accept).is_some());
            relay::Taken::next(bridge).answer(r#"{"ok":{"missing":true}}"#);
            labelled_rules(bridge, &state);
        });
        assert_eq!(r["outcome"], "clean", "{r}");
        assert!(r["why"].as_str().unwrap().contains("labels"), "{r}");
        assert!(find(&r, "evt.roles.ready").is_none(), "{r}");
        let known = json!({"ok":{"revision":4,"value":{"repo":"demo","issue":12,"folded":{},
            "labels":["risk:ordinary"]}}});
        let r = p.played(&again(&assign(), 3), |bridge| {
            assert!(prepared::serve(bridge, prepared::accept).is_some());
            labelled_rules(bridge, &known);
            stands(bridge);
        });
        assert_eq!(p.sent(&r)["headline"], "Sooner.");
        assert_eq!(p.runs(), 1);
    }
}

/// The first rule that surely applies decides, and a rule of another repository never does.
#[test]
fn a_task_without_labels_waits_for_none_that_cannot_choose_its_reviewers() {
    for chars in [None, Some(10)] {
        let p = passed();
        if let Some(chars) = chars {
            let limit = format!("[roles]\n[seat-codex]\nmax_prompt_chars = {chars}\n");
            p.f.host_file(&limit);
        }
        let r = p.played(&p.pass, |bridge| {
            assert!(prepared::serve(bridge, prepared::accept).is_some());
            relay::Taken::next(bridge).answer(r#"{"ok":{"missing":true}}"#);
            let path = json!([{"stage":[{"id":"review"}]}]);
            let rules = json!({
                "accounts":{"a":{"host":"host-a","runtime":"codex"}},
                "mix":[{"role":"review","class":"complex","models":[{"accounts":["a"]}]}],
                "review":{"rule":[
                    {"when":{"repo":["other"],"risk":["sensitive"]},"path":path},
                    {"when":{"repo":["demo"]},"path":path},
                    {"when":{"risk":["sensitive"]},"path":path}]}
            });
            let read = relay::Taken::next(bridge);
            assert_eq!(read.1["read"], json!({"doc":"doc.rules"}));
            // The task's state is not asked for.
            read.answer(&json!({"ok":{"revision":7,"value":rules}}).to_string());
        });
        if chars.is_some() {
            refused_ready(&p.f, &r, "10 characters");
            assert!(p.journal()["pass"].get("unsent").is_none());
        } else {
            assert_eq!(p.sent(&r)["headline"], "Sooner.");
        }
        assert_eq!(p.runs(), 1);
    }
}

/// The bridge saved the writer of another order, and its answer was lost. The head is the same.
#[test]
fn a_writer_whose_answer_was_lost_took_the_place_of_the_order_too() {
    let p = passed();
    p.put_off();
    let head = p.f.head();
    let other = again(&sendback(), 3);
    let (r, asked) = p.f.bound(&other, |_| None);
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    assert_eq!(asked.expect("a request")["writes"], true);
    assert_eq!(p.journal()["successor"]["turn"], other["turn_id"]);

    p.f.model("true");
    let mut first = again(&assign(), 4);
    first["owed"] = json!({"turn":"evt-other","writer":other["turn_id"]});
    let r = p.f.turn(&first);
    assert_eq!(r["owed_end"]["pushed"], true, "{r}");
    assert_eq!(
        (r["owed_end"]["head"].as_str(), p.f.head()),
        (Some(&*head), head.clone())
    );
    assert!(find(&r, "evt.roles.ready").is_none(), "{r}");
    assert_eq!(p.runs(), 2);
}

#[test]
fn the_ready_of_an_override_takes_the_place_of_one_that_waits() {
    let p = passed();
    p.put_off();
    p.f.pull(&p.f.head());
    let r = p.f.turn(&p.f.overrides());
    let body = &find(&r, "evt.roles.ready").unwrap_or_else(|| panic!("{r}"))["body"];
    assert!(
        body.get("override").is_some() && body.get("tested").is_none(),
        "{body}"
    );
    let pass = &p.journal()["pass"];
    assert!(pass["run"] == RUN && pass.get("unsent").is_none(), "{pass}");

    p.f.model("true");
    let r = p.f.turn(&again(&assign(), 3));
    assert!(find(&r, "evt.roles.ready").is_none(), "{r}");
    assert_eq!(p.runs(), 2);
    let prompt = fs::read_to_string(p.f.root.join("prompt")).unwrap();
    assert!(!prompt.contains("has not gone out"), "{prompt}");
}
