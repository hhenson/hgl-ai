//! hgl-ai#8155: the journal keeps the release pass of a head, and each later Ready there goes
//! out with it.
use super::busy::again;
use super::main_moved::said;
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

fn no_rules(read: relay::Taken) {
    assert_eq!(read.1["read"], json!({"doc":"doc.rules"}));
    read.answer(&json!({"error":UNREAD}).to_string());
}

impl Passed {
    /// The bound turn `req`, for which `bridge` answers each request of the role.
    fn played(&self, req: &Value, bridge: impl FnOnce(&std::net::TcpListener)) -> Value {
        for fifo in ["held", "go"] {
            // Of the turn before it.
            let _ = fs::remove_file(self.f.root.join(fifo));
        }
        let waits = |_| panic!("the agent waited for the test");
        self.f.while_held_with(req, &prepared::ARGS, bridge, waits)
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
    let r = p.f.turn(&again(&assign(), 4));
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
    assert_eq!(p.sent(&p.f.turn(&p.pass))["headline"], "Sooner.");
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

    // The limits are checked for it too, and the new words wait with the pass.
    p.f.model(&reword("").replace("Clearer.", "Newest."));
    let r = p.played(&req, |bridge| {
        no_rules(relay::Taken::next(bridge));
        assert!(prepared::serve(bridge, prepared::accept).is_some());
        // After the run.
        no_rules(relay::Taken::next(bridge));
    });
    p.kept(&r);
    assert_eq!(
        p.sent(&p.f.turn(&again(&assign(), 5)))["headline"],
        "Newest."
    );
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
