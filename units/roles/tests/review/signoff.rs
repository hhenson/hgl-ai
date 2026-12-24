use super::*;

const TOPIC: &str = "sessions/topic.architect.demo.12.1";

impl Fixture {
    pub fn architect() -> Self {
        let f = Self::reviewer();
        let adaptor = f.root.join("bin/seat-claude");
        let text = fs::read_to_string(&adaptor).unwrap();
        fs::write(
            &adaptor,
            text.replace("= reviewer ]", "= architect ]")
                .replace("--kind receipt", "--kind signoff"),
        )
        .unwrap();
        f
    }

    /// The request as the bridge writes it for a control seat's topic.
    pub fn signoff(&self) -> Value {
        let mut req = self.review("review", "clean");
        req["turn_id"] = json!("20261219T100000Z-host-a-architect-demo-12-1-1");
        req["role"] = json!("architect");
        req["seat"] = json!({"kind":"control","name":"architect"});
        req["target"] = json!({"kind":"inbox"});
        req["topic"] = json!({"seat":{"kind":"topic","name":"architect","repo":"demo","issue":12}});
        let mut note = contract("roles/note.signoff.v1.examples/ok/ask.json");
        note["env"]["to"] = json!("architect");
        note["env"]["about"]["head"] = json!(self.head());
        req["notes"][0]["note"] = note;
        let mut answer = read(self.root.join("receipt"));
        answer["kind"] = json!("signoff");
        answer["reviewer"] = req["seat"].clone();
        fs::write(self.root.join("receipt"), answer.to_string()).unwrap();
        fs::write(self.root.join("session"), TOPIC).unwrap();
        req
    }

    /// Run the turn. It leaves the checkout, the index and the forge as they
    /// were, holds the tree as the topic and says nothing but `kinds`.
    pub fn signed(&self, req: &Value, outcome: &str, kinds: &[&str]) -> Value {
        let state = || {
            (
                self.head(),
                self.git
                    .run(
                        &self.src,
                        ["status", "--porcelain", "--untracked-files=all"],
                    )
                    .unwrap(),
                self.git.run(&self.forge, ["show-ref"]).unwrap(),
            )
        };
        let before = state();
        let r = self.turn(req);
        assert_eq!(r["outcome"], outcome, "{r}");
        assert_eq!(before, state());
        assert!(!self.src.parent().unwrap().join("work.json").exists());
        assert!(r.get("round_end").is_none() && r.get("handoff").is_none());
        assert_eq!(r["record"]["can_write"], false);
        assert_eq!(r["record"]["role"], req["role"]);
        let sent = r["messages"].as_array().unwrap().iter();
        let sent: Vec<_> = sent
            .map(|m| m["kind"].as_str().unwrap())
            .filter(|k| *k != "evt.roles.run")
            .collect();
        assert_eq!(sent, kinds);
        let user = json!({"kind":"turn","seat":req["topic"]["seat"],"turn":req["turn_id"]});
        assert_eq!(
            self.tree.runs().last().unwrap()["request"],
            json!({"user":user,"task":{"repo":"demo","issue":12},"at":self.head()})
        );
        assert_eq!(
            self.free.runs().last().unwrap()["request"],
            json!({"key":"host-a=demo=12","user":user})
        );
        r
    }
}

#[test]
fn an_architect_signs_once_at_the_exact_head_and_its_topic_goes_on() {
    let f = Fixture::architect();
    let prompt = || fs::read_to_string(f.root.join("prompt")).unwrap();
    let first = f.signoff();
    let r = f.signed(&first, "clean", &["evt.roles.signoff"]);
    let signoff = find(&r, "evt.roles.signoff").unwrap();
    assert_eq!(signoff["about"], first["notes"][0]["note"]["env"]["about"]);
    let mut body = read(f.root.join("receipt"));
    body["limitations"] = json!("");
    body["request"] = first["notes"][0]["seq"].clone();
    assert_eq!(signoff["body"], body);
    assert_eq!(body["reviewer"], first["seat"]);
    assert_eq!(body["head"], f.head());
    let ack = read(f.root.join("ack"));
    assert_eq!(ack["note"]["body"], body);
    assert_eq!(ack["note"]["env"]["kind"], "evt.roles.signoff");
    assert_eq!(ack["note"]["env"]["v"], 2);
    let errors = check(
        "cmd.roles.note-send.v1",
        &json!({"args":["--kind","signoff","--body-file","receipt","--json"],"result":ack,"exit":0}),
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert!(prompt().contains("+first") && prompt().contains("Task thread"));

    // Only the topic's session is writable, in the seat's sandbox.
    let cap = f.cap.runs();
    let args = cap[0]["args"].as_array().unwrap();
    assert!(args.windows(2).any(|w| w == ["--profile", "seat"]));
    let grants: Vec<_> = args
        .windows(2)
        .filter(|w| w[0] == "--writable")
        .map(|w| w[1].clone())
        .collect();
    assert_eq!(grants, vec![json!(f.root.join(TOPIC))]);
    let binding = json!({"seat":first["topic"]["seat"],"number":1});
    assert_eq!(f.location.runs()[0]["request"]["binding"], binding);
    assert_eq!(read(f.root.join("actual-binding")), binding);
    let args = |i: usize| f.run.runs()[i]["args"].as_array().unwrap().clone();
    assert!(
        args(0)
            .windows(2)
            .any(|w| w == ["--serves", "architect-demo#12"])
    );
    assert!(!args(0).contains(&json!("--resume")));

    // A new head is asked anew. The bridge gives the session, not the thread.
    f.change("corrected");
    let mut second = f.signoff();
    second["notes"][0]["seq"] = json!(116999);
    let mut answer = read(f.root.join("receipt"));
    answer["request"] = first["notes"][0]["seq"].clone();
    fs::write(f.root.join("receipt"), answer.to_string()).unwrap();
    second["turn_id"] = json!("20261219T110000Z-host-a-architect-demo-12-1-2");
    second.as_object_mut().unwrap().remove("thread");
    let session = r["run"]["session"].clone();
    second["binding"]["session"] = session.clone();
    second["topic"]["session"] = session.clone();
    let r = f.signed(&second, "clean", &["evt.roles.signoff"]);
    let body = &find(&r, "evt.roles.signoff").unwrap()["body"];
    assert_eq!(
        (&body["head"], &body["request"]),
        (&json!(f.head()), &json!(116999))
    );
    assert!(
        args(1)
            .windows(2)
            .any(|w| w[0] == "--resume" && w[1] == session)
    );
    assert!(prompt().contains("+corrected") && !prompt().contains("Task thread"));
}

#[test]
fn an_architect_withholds_with_its_reasons_and_sends_one_answer() {
    let f = Fixture::architect();
    let req = f.signoff();
    let valid = read(f.root.join("receipt"));
    let mut script = String::new();
    for (field, wrong) in [
        ("verdict", json!("findings")),
        ("kind", json!("review")),
        ("reviewer", req["topic"]["seat"].clone()),
        ("head", valid["main"].clone()),
    ] {
        let mut bad = valid.clone();
        bad[field] = wrong;
        fs::write(f.root.join(field), bad.to_string()).unwrap();
        script.push_str(&format!(
            "if hgl-ai note send --kind signoff --body-file {field} >bad 2>&1; then exit 1; fi\n"
        ));
    }
    for kind in ["receipt", "ready", "done"] {
        script.push_str(&format!(
            "if hgl-ai note send --kind {kind} --body-file receipt >bad 2>&1; then exit 1; fi\n"
        ));
    }
    fs::write(f.root.join("before"), &script).unwrap();
    let blocked = "hgl-ai note send --kind blocked --body 'file:1 breaks the contract'";
    fs::write(
        f.root.join("after"),
        format!("if {blocked} >bad 2>&1; then exit 1; fi"),
    )
    .unwrap();
    f.signed(&req, "clean", &["evt.roles.signoff"]);

    // A withheld sign-off is a blocked event at the same head, and no sign-off.
    script.push_str(&format!("{blocked} >withheld\n"));
    fs::write(f.root.join("before"), &script).unwrap();
    fs::rename(f.root.join("receipt"), f.root.join("saved")).unwrap();
    fs::write(
        f.root.join("after"),
        "if hgl-ai note send --kind signoff --body-file saved >bad 2>&1; then exit 1; fi",
    )
    .unwrap();
    let r = f.signed(&req, "clean", &["evt.roles.blocked"]);
    let event = find(&r, "evt.roles.blocked").unwrap();
    assert_eq!(event["body"]["text"], "file:1 breaks the contract");
    assert_eq!(event["about"], req["notes"][0]["note"]["env"]["about"]);

    fs::remove_file(f.root.join("before")).unwrap();
    fs::remove_file(f.root.join("after")).unwrap();
    let r = f.signed(&req, "failed", &[]);
    names(&r, "missing sign-off", &[&merge(&req)]);
}

/// hgl-ai#4781: the head of an earlier life's request is not one to land.
#[test]
fn a_signoff_that_tree_refuses_as_removed_names_no_landing() {
    let f = Fixture::architect();
    let req = f.signoff();
    let answer = f.root.join("make-answer");
    fs::write(
        &answer,
        json!({"code":"removed","error":"the place was removed"}).to_string(),
    )
    .unwrap();
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    let ways = [
        "`hgl-ai tree reopen host-a=demo=12 --reason TEXT`",
        "`hgl-ai bridge override drop NOTE --at REVISION --reason TEXT`",
        "`hgl-ai coordinator why demo#12`",
    ];
    names(&r, "removed", &ways);
    assert!(!r.to_string().contains("override merge"), "{r}");

    // Opened again, the place serves the request.
    fs::remove_file(answer).unwrap();
    f.signed(&req, "clean", &["evt.roles.signoff"]);
}

#[test]
fn a_signoff_does_not_leave_a_failed_run_or_a_changed_checkout() {
    let f = Fixture::architect();
    let req = f.signoff();
    fs::write(f.root.join("after"), "exit 1").unwrap();
    f.signed(&req, "failed", &[]);
    fs::write(
        f.root.join("after"),
        "echo unexpected >work/demo-12/src/file",
    )
    .unwrap();
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "failed");
    assert_eq!(r["failure"]["why"], "dirty review checkout");
    assert!(find(&r, "evt.roles.signoff").is_none());
    // The next ask finds the tree at another head and launches nothing.
    let runs = f.cap.runs().len();
    f.git.run(&f.src, ["checkout", "-q", "--", "file"]).unwrap();
    f.change("newer");
    assert_eq!(f.turn(&req)["outcome"], "prep-failed");
    assert_eq!(f.cap.runs().len(), runs);
}
