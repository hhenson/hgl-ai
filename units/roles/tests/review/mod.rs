use super::*;

impl Fixture {
    fn reviewer() -> Self {
        let f = Self::new();
        f.tree.answer("reviewer-at-head.json").unwrap();
        fs::write(f.root.join("task-main"), f.head()).unwrap();
        // Like tree make, keep the object store outside the task checkout.
        let shared = f.root.join("shared");
        fs::rename(&f.src, &shared).unwrap();
        f.git.run(&shared, ["checkout", "-q", "--detach"]).unwrap();
        f.git
            .run(
                &shared,
                ["worktree", "add", "-q", f.src.to_str().unwrap(), "q12-fix"],
            )
            .unwrap();
        assert!(f.src.join(".git").is_file());
        f.change("first");
        script(
            &f.root.join("bin/seat-claude"),
            r#"
if [ "$1" = where ]; then
    session=$(cat session)
    mkdir -p "$session"
    location/program "$@" | sed "s|sessions/impl-demo-12.2|$session|"
    exit
fi
[ "$HGL_AI_ROLE" = reviewer ]
[ -z "${HGL_AI_NOTE_ROUTES_READY:-}" ]
[ "$1" = run ] && [ "$6" = --binding ]
cp "$7" actual-binding
cat >prompt
if [ -f before ]; then sh before; fi
if [ -f receipt ]; then
    hgl-ai note send --kind receipt --to coordinator --body-file receipt --json >ack
fi
if [ -f after ]; then sh after; fi
exec run/program "$@"
"#,
        );
        f
    }

    fn change(&self, text: &str) {
        fs::write(self.src.join("file"), text).unwrap();
        self.git.run(&self.src, ["add", "file"]).unwrap();
        self.git.run(&self.src, ["commit", "-qm", text]).unwrap();
        self.git
            .run(&self.src, ["push", "-q", "origin", "HEAD"])
            .unwrap();
    }

    fn review(&self, role: &str, verdict: &str) -> Value {
        let mut req = assign();
        req.as_object_mut().unwrap().remove("create");
        req["turn_id"] = json!(format!("20261219T100000Z-host-a-{role}-demo-12-1-1"));
        req["role"] = json!("reviewer");
        req["seat"]["role"] = json!(role);
        req["target"]["head"] = json!(self.head());
        let mut note = read(roots()[0].join("roles/note.review.v2.examples/ok/round-1.json"));
        note["env"].as_object_mut().unwrap().remove("to");
        note["env"]["to_parts"] = req["seat"].clone();
        note["env"]["about"]["head"] = req["target"]["head"].clone();
        note["body"]["text"] = json!("Review demo#40.");
        req["notes"][0]["note"] = note;
        let main = fs::read_to_string(self.root.join("task-main")).unwrap();
        let receipt = json!({"repo":"demo","pr":40,"head":self.head(),"main":main,
            "reviewer":req["seat"],"family":req["binding"]["family"],"model":req["binding"]["model"],
            "verdict":verdict,"evidence":"Checked drain."});
        fs::write(self.root.join("receipt"), receipt.to_string()).unwrap();
        fs::write(
            self.root.join("session"),
            format!("sessions/worker.{role}.demo.12.1"),
        )
        .unwrap();
        req
    }

    fn checked_review(&self, req: &Value, outcome: &str) -> Value {
        let src = &self.src;
        let git_dir = self
            .git
            .run(src, ["rev-parse", "--absolute-git-dir"])
            .unwrap();
        let snapshot = || {
            (
                self.head(),
                self.git
                    .run(src, ["status", "--porcelain", "--untracked-files=all"])
                    .unwrap(),
                fs::read(src.join("file")).unwrap(),
                self.git.run(&self.forge, ["show-ref"]).unwrap(),
                fs::read(Path::new(git_dir.trim()).join("index")).unwrap(),
            )
        };
        let before = snapshot();
        let i = self.tree.runs().len();
        let r = self.turn(req);
        assert_eq!(r["outcome"], outcome, "{r}");
        assert_eq!(before, snapshot());
        assert!(!src.parent().unwrap().join("work.json").exists());
        assert!(r.get("round_end").is_none() && r.get("owed_end").is_none());
        assert!(
            r["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["kind"] == "evt.roles.run"
                    || (outcome == "clean" && m["kind"] == "evt.roles.receipt"))
        );
        let make = &self.tree.runs()[i]["request"];
        let user = json!({"kind":"turn","seat":req["seat"],"turn":req["turn_id"]});
        assert_eq!(
            make,
            &json!({"user":user,"task":{"repo":"demo","issue":12},"at":req["target"]["head"]})
        );
        let free = self.free.runs();
        assert_eq!(free.len(), i + 1);
        assert_eq!(
            free[i]["request"],
            json!({"key":"host-a=demo=12","user":user})
        );
        if let Some(record) = r.get("record") {
            assert_eq!(record["can_write"], false);
            assert_eq!(record["role"], "reviewer");
            assert_eq!(record["seat"], req["seat"]);
        }
        r
    }

    fn review_run(&self, req: &Value, verdict: &str, i: usize) -> Value {
        let r = self.checked_review(req, "clean");
        let role = req["seat"]["role"].as_str().unwrap();
        let binding = json!({"seat":req["seat"],"number":1});
        assert_eq!(
            self.location.runs()[i]["request"],
            json!({"account":"claude-a","binding":binding})
        );
        assert_eq!(read(self.root.join("actual-binding")), binding);
        let cap = self.cap.runs();
        let args = cap[i]["args"].as_array().unwrap();
        assert!(args.windows(2).any(|w| w == ["--profile", "reviewer"]));
        let grants: Vec<_> = args
            .windows(2)
            .filter(|w| w[0] == "--writable")
            .map(|w| w[1].clone())
            .collect();
        assert_eq!(
            grants,
            vec![json!(
                self.root.join(format!("sessions/worker.{role}.demo.12.1"))
            )]
        );
        let runs = self.run.runs();
        let args = runs[i]["args"].as_array().unwrap();
        assert!(args.windows(4).any(|w| w
            == [
                "--account",
                "claude-a",
                "--serves",
                &format!("{role}-demo#12")
            ]));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--cwd" && w[1] == json!(self.src))
        );
        assert_eq!(
            args.windows(2).find(|w| w[0] == "--resume").map(|w| &w[1]),
            req["binding"].get("session")
        );
        let receipt = find(&r, "evt.roles.receipt").unwrap();
        assert_eq!(receipt["about"], req["notes"][0]["note"]["env"]["about"]);
        assert_eq!(receipt["body"]["reviewer"], req["seat"]);
        assert_eq!(receipt["body"]["verdict"], verdict);
        assert_eq!(receipt["body"]["pr"], 40);
        assert_eq!(receipt["body"]["head"], self.head());
        assert_eq!(
            receipt["body"]["main"],
            read(self.root.join("receipt"))["main"]
        );
        assert_eq!(
            receipt["body"]["receipt_checkout"]["request"],
            req["notes"][0]["seq"]
        );
        let ack = read(self.root.join("ack"));
        assert_eq!(ack["note"]["body"], receipt["body"]);
        assert_eq!(ack["note"]["env"]["v"], 2);
        let errors = Contracts::open(&roots()).unwrap().check("cmd.roles.note-send.v1",
            &json!({"args":["--kind","receipt","--body-file","receipt","--json"],"result":ack,"exit":0}));
        assert!(errors.is_empty(), "{errors:?}");
        r
    }
}

#[test]
fn full_findings_then_same_worker_delta_then_a_fresh_final() {
    let f = Fixture::reviewer();
    let prompt = || fs::read_to_string(f.root.join("prompt")).unwrap();
    let first = f.review("review", "findings");
    let result = f.review_run(&first, "findings", 0);
    assert!(prompt().contains("Read the whole diff") && prompt().contains("Fix drain"));
    assert!(prompt().contains("+first"));
    let main = &find(&result, "evt.roles.receipt").unwrap()["body"]["main"];
    let earlier = f.head();
    f.change("corrected");
    let mut second = f.review("review", "clean");
    second["turn_id"] = json!("20261219T110000Z-host-a-review-demo-12-1-2");
    second.as_object_mut().unwrap().remove("thread");
    second["binding"]["session"] = result["run"]["session"].clone();
    second["notes"][0]["seq"] = json!(116030);
    let note = &mut second["notes"][0]["note"];
    note["env"]["id"] = json!("note-round-two");
    note["body"]["review"] = json!({"round":2,"earlier":earlier,"earlier_scope":[main,null],
        "findings":[{"seq":116020,"reviewer":first["seat"],"link":"pulls/40","text":"drain answers early"}]});
    f.review_run(&second, "clean", 1);
    assert!(prompt().contains(&format!("git diff {earlier} {}", f.head())));
    assert!(prompt().contains("-first") && prompt().contains("+corrected"));
    assert!(prompt().contains("drain answers early") && !prompt().contains("Task thread"));
    let mut last = f.review("review-final", "clean");
    last["binding"]["session"] = result["run"]["session"].clone();
    assert!(!f.command(&last).output().unwrap().status.success());
    last["binding"].as_object_mut().unwrap().remove("session");
    f.review_run(&last, "clean", 2);
    assert!(prompt().contains("Read the whole diff") && !prompt().contains("drain answers early"));
}

#[test]
fn a_busy_or_dirty_or_different_task_is_never_repaired_or_launched() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    let dirty = f.src.join("local");
    fs::write(&dirty, "keep").unwrap();
    f.checked_review(&req, "prep-failed");
    assert_eq!(fs::read_to_string(&dirty).unwrap(), "keep");
    fs::remove_file(dirty).unwrap();
    f.change("newer");
    f.checked_review(&req, "prep-failed");
    let mut other = f.review("review", "clean");
    other["seat"]["issue"] = json!(13);
    other["target"]["issue"] = json!(13);
    other["notes"][0]["note"]["env"]["to_parts"]["issue"] = json!(13);
    other["notes"][0]["note"]["env"]["about"]["issue"] = json!(13);
    assert_eq!(f.turn(&other)["outcome"], "prep-failed");
    assert_eq!(f.free.runs()[2]["request"]["key"], "host-a=demo=13");
    f.tree.answer("in-use.json").unwrap();
    assert_eq!(f.turn(&req)["outcome"], "busy");
    assert_eq!(f.free.runs().len(), 3);
    assert!(f.cap.runs().is_empty());
}

#[test]
fn only_one_checked_receipt_can_leave_a_successful_turn() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    let valid = read(f.root.join("receipt"));
    let mut script = String::new();
    for (field, wrong) in [
        ("kind", json!("signoff")),
        ("pr", json!(12)),
        ("main", json!(f.head())),
        ("head", valid["main"].clone()),
        ("reviewer", json!("review-demo#12")),
        ("model", json!("other")),
        ("evidence", json!(" ")),
        ("review_base", valid["main"].clone()),
    ] {
        let mut bad = valid.clone();
        bad[field] = wrong;
        fs::write(f.root.join(field), bad.to_string()).unwrap();
        script.push_str(&format!(
            "if hgl-ai note send --kind receipt --body-file {field} >bad 2>&1; then exit 1; fi\n"
        ));
    }
    for flag in [
        "--kind ready",
        "--kind signoff",
        "--kind receipt --to other",
        "--kind receipt --priority high",
        "--kind receipt --unit demo",
        "--kind debug --build 20261218-170500-9c2e41",
    ] {
        script.push_str(&format!(
            "if hgl-ai note send {flag} --body-file receipt >bad 2>&1; then exit 1; fi\n"
        ));
    }
    fs::write(f.root.join("before"), script).unwrap();
    fs::write(
        f.root.join("after"),
        "if hgl-ai note send --kind receipt --body-file receipt >bad 2>&1; then exit 1; fi",
    )
    .unwrap();
    f.review_run(&req, "clean", 0);
    fs::write(f.root.join("after"), "exit 1").unwrap();
    f.checked_review(&req, "failed");
    fs::remove_file(f.root.join("receipt")).unwrap();
    fs::remove_file(f.root.join("before")).unwrap();
    fs::remove_file(f.root.join("after")).unwrap();
    let r = f.checked_review(&req, "failed");
    assert_eq!(r["failure"]["why"], "missing review receipt");
}

#[test]
fn reviewer_cannot_grant_the_task_as_its_session_or_publish_after_a_lost_release() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    fs::write(f.root.join("session"), "work/demo-12").unwrap();
    f.checked_review(&req, "failed");
    assert!(f.cap.runs().is_empty());
    let req = f.review("review", "clean");
    f.free.answer("read-error.json").unwrap();
    let r = f.checked_review(&req, "failed");
    assert!(r.get("run").is_none());
    assert!(r["failure"]["why"].as_str().unwrap().contains("tree free"));
}

fn detach(f: &Fixture) {
    f.git.run(&f.src, ["checkout", "--detach", "-q"]).unwrap();
    let mut made = read(roots()[0].join("tree/cmd.tree.make.v1.examples/ok/reviewer-at-head.json"))
        ["result"]
        .take();
    let file = &mut made["file"];
    file.as_object_mut().unwrap().remove("branch");
    file["review"] = json!(true);
    for field in ["head", "start", "main", "base"] {
        file[field] = json!(f.head());
    }
    fs::write(f.root.join("detached"), made.to_string()).unwrap();
}

#[test]
fn detached_task_at_the_requested_head_uses_main_not_the_detached_tip() {
    let f = Fixture::reviewer();
    let req = f.review("review-light", "clean");
    detach(&f);
    f.review_run(&req, "clean", 0);
}

#[test]
fn a_checkout_changed_after_the_ack_loses_the_receipt_and_keeps_the_edit() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    fs::write(
        f.root.join("after"),
        "echo unexpected >work/demo-12/src/file",
    )
    .unwrap();
    let r = f.turn(&req);
    assert!(f.root.join("ack").is_file());
    assert_eq!(r["outcome"], "failed");
    assert_eq!(r["failure"]["why"], "dirty review checkout");
    assert!(find(&r, "evt.roles.receipt").is_none());
    assert_eq!(
        fs::read_to_string(f.src.join("file")).unwrap(),
        "unexpected\n"
    );
    assert_eq!(f.free.runs().len(), 1);
}

#[test]
fn a_moved_main_widens_the_scope_and_a_pinned_base_stays_pinned() {
    for detached in [false, true] {
        let f = Fixture::reviewer();
        let earlier = f.head();
        f.change("fixed");
        if detached {
            detach(&f);
        }
        let old = fs::read_to_string(f.root.join("task-main")).unwrap();
        let shared = f.root.join("shared");
        f.git
            .run(&shared, ["commit", "--allow-empty", "-qm", "new main"])
            .unwrap();
        f.git
            .run(&shared, ["push", "-q", "origin", "HEAD:main"])
            .unwrap();
        let new = f
            .git
            .run(&shared, ["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_owned();
        // tree make(at) fetches objects without updating the tracking ref.
        f.git
            .run(&shared, ["update-ref", "refs/remotes/origin/main", &old])
            .unwrap();
        let mut req = f.review("review", "clean");
        req["notes"][0]["note"]["body"]["review"] =
            json!({"round":2,"earlier":earlier,"earlier_scope":[old,null]});
        let mut receipt = read(f.root.join("receipt"));
        receipt["main"] = json!(new);
        fs::write(f.root.join("receipt"), receipt.to_string()).unwrap();
        f.review_run(&req, "clean", 0);
        let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
        assert!(
            prompt.contains("whole assigned diff")
                && prompt.contains("+fixed")
                && !prompt.contains("-first")
        );

        req["notes"][0]["note"]["body"]["base"] = json!(old);
        req["notes"][0]["note"]["body"]["review"]["review_base"] = json!(earlier);
        receipt["main"] = json!(old);
        receipt["review_base"] = json!(earlier);
        fs::write(f.root.join("receipt"), receipt.to_string()).unwrap();
        let r = f.review_run(&req, "clean", 1);
        let body = &find(&r, "evt.roles.receipt").unwrap()["body"];
        assert_eq!(body["receipt_checkout"]["base"], old);
        assert_eq!(body["review_base"], earlier);
        let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
        assert!(prompt.contains("-first") && prompt.contains("+fixed"));
    }
}

#[test]
fn first_round_failure_leaves_a_fresh_binding_for_the_new_note() {
    let f = Fixture::reviewer();
    let mut req = f.review("review", "clean");
    fs::rename(f.root.join("receipt"), f.root.join("saved")).unwrap();
    let result = f.checked_review(&req, "failed");
    assert_eq!(result["failure"]["why"], "missing review receipt");
    assert!(result.get("run").is_none());
    assert!(find(&result, "evt.roles.run").is_some());
    req["notes"][0]["note"]["env"]["id"] = json!("note-retry");
    req["notes"][0]["seq"] = json!(116030);
    req["turn_id"] = json!("20261219T110000Z-host-a-review-demo-12-1-2");
    fs::rename(f.root.join("saved"), f.root.join("receipt")).unwrap();
    let retried = f.review_run(&req, "clean", 1);
    assert!(retried["run"]["session"].is_string());
    assert!(
        fs::read_to_string(f.root.join("prompt"))
            .unwrap()
            .contains("Read the whole diff")
    );
}

#[test]
fn a_duplicate_cannot_take_or_free_the_running_turns_claim() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    // The active adaptor synchronously replays the very same request.
    // A second make would succeed in the player just as in tree.
    fs::write(
        f.root.join("before"),
        r#"
XDG_STATE_HOME="$PWD/state" roles roles turn --request request --json >duplicate
test ! -f released
"#,
    )
    .unwrap();
    f.review_run(&req, "clean", 0);
    assert_eq!(read(f.root.join("duplicate"))["outcome"], "busy");
    assert_eq!(f.tree.runs().len(), 1);
    assert_eq!(f.free.runs().len(), 1);
}

#[test]
fn both_prep_and_release_errors_survive() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    f.free.answer("read-error.json").unwrap();
    fs::write(f.src.join("dirty"), "keep").unwrap();
    let r = f.checked_review(&req, "prep-failed");
    let why = r["why"].as_str().unwrap();
    assert!(
        why.contains("dirty review checkout") && why.contains("tree free failed"),
        "{why}"
    );
}
