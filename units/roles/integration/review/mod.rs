use super::*;
mod delta;
mod read;
pub mod signoff;

impl Fixture {
    pub fn reviewer() -> Self {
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

    pub fn change(&self, text: &str) {
        fs::write(self.src.join("file"), text).unwrap();
        self.git.run(&self.src, ["add", "file"]).unwrap();
        self.git.run(&self.src, ["commit", "-qm", text]).unwrap();
        self.git
            .run(&self.src, ["push", "-q", "origin", "HEAD"])
            .unwrap();
    }

    pub fn review(&self, role: &str, verdict: &str) -> Value {
        let mut req = assign();
        req.as_object_mut().unwrap().remove("create");
        req["turn_id"] = json!(format!("20261219T100000Z-host-a-{role}-demo-12-1-1"));
        req["role"] = json!("reviewer");
        req["seat"]["role"] = json!(role);
        req["target"]["head"] = json!(self.head());
        let mut note = contract("roles/note.review.v2.examples/ok/round-1.json");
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
        // The journal has what the session was given, and nothing of a writer.
        let journal = src.parent().unwrap().join("work.json");
        if journal.exists() {
            let kept = read(journal);
            assert!(kept.as_object().unwrap().keys().all(|k| k == "given"));
        }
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
            if req["notes"][0]["note"]["body"]["review"]["round"] == 1 {
                None
            } else {
                req["binding"].get("session")
            }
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
        let errors = check(
            "cmd.roles.note-send.v1",
            &json!({"args":["--kind","receipt","--body-file","receipt","--json"],"result":ack,"exit":0}),
        );
        assert!(errors.is_empty(), "{errors:?}");
        r
    }
}

#[test]
fn an_oversize_prompt_stops_before_the_review_starts() {
    let f = Fixture::reviewer();
    f.host_file("[roles]\n[seat-claude]\nmax_prompt = 10\n");
    let req = f.review("review", "clean");
    let result = f.checked_review(&req, "prep-failed");
    names(
        &result,
        "review prompt with diff is too large",
        &["10 bytes", "Split"],
    );
    assert!(f.cap.runs().is_empty());
    assert!(f.run.runs().is_empty());
}

#[test]
fn a_smaller_selected_codex_seat_refuses_before_preparation() {
    let f = Fixture::reviewer();
    f.change("café");
    // The diff itself fits the default and the local byte limit. The rendered
    // instructions and diff together exceed the selected seat's character limit.
    f.host_file("[roles]\n[seat-codex]\nmax_prompt_chars = 1000\n");
    let mut req = f.review("review", "clean");
    req["binding"]["runtime"] = json!("codex");
    let result = f.while_held_with(
        &req,
        &prepared::ARGS,
        |bridge| {
            review_rules(bridge, "remote");
            assert!(prepared::serve(bridge, |p| panic!("prepared review: {p}")).is_none());
        },
        |_| panic!("a model ran"),
    );
    names(
        &result,
        "review prompt with diff is too large",
        &["16777216 bytes and 1000 characters", "Split"],
    );
    assert!(f.cap.runs().is_empty());
    assert!(f.run.runs().is_empty());
}

#[test]
fn full_findings_then_same_worker_delta_then_a_fresh_final() {
    let f = Fixture::reviewer();
    let prompt = || fs::read_to_string(f.root.join("prompt")).unwrap();
    let mut first = f.review("review", "findings");
    let before = json!({"id":7,"author":"alex","body":"said before","at":"2026-12-19T09:59:59Z"});
    first["thread"]["text"]["comments"] = json!([before]);
    let result = f.review_run(&first, "findings", 0);
    assert!(prompt().contains("said before"));
    assert!(prompt().contains("Read the whole diff") && prompt().contains("Fix drain"));
    assert!(prompt().contains("+first") && prompt().contains("one plain sentence for the owner"));
    // A reviewer asks for no build, test or debugger.
    for kind in ["ready", "write-tests", "debug"] {
        assert!(!prompt().contains(&format!("--kind {kind}")), "{kind}");
    }
    let main = &find(&result, "evt.roles.receipt").unwrap()["body"]["main"];
    let earlier = f.head();
    f.change("corrected");
    let mut second = f.review("review", "clean");
    second["turn_id"] = json!("20261219T110000Z-host-a-review-demo-12-1-2");
    // The bridge gives a reviewer the thread and its notes in every round.
    // One comment was made before the first round, and state had not folded it by then.
    second["thread"]["text"]["comments"] = json!([
        {"id":6,"author":"alex","body":"a late ruling","at":"2026-12-01T10:00:00Z"},
        before]);
    second["history"] = json!([first["notes"][0]["note"]]);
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
    assert!(prompt().contains("a late ruling") && !prompt().contains("said before"));

    // A dispute: the same head once more.
    let mut third = f.review("review", "clean");
    third["turn_id"] = json!("20261219T120000Z-host-a-review-demo-12-1-3");
    third["binding"]["session"] = result["run"]["session"].clone();
    let note = &mut third["notes"][0]["note"];
    note["env"]["id"] = json!("note-round-three");
    note["body"]["text"] = json!("Review demo#40. The author's Ready:\n> Finding 1 is ruled on.");
    note["body"]["review"] = json!({"round":3,"earlier":f.head(),"earlier_scope":[main,null],
        "findings":[{"seq":116031,"reviewer":first["seat"],"link":"pulls/40","text":"drain leaks"}]});
    f.review_run(&third, "clean", 2);
    let told = prompt();
    assert!(told.contains("Answer each disputed finding") && told.contains("is ruled on"));
    assert!(told.contains("drain leaks") && !told.contains("whole assigned diff"));
    let mut last = f.review("review-final", "clean");
    last["binding"]["session"] = result["run"]["session"].clone();
    assert!(!f.command(&last).output().unwrap().status.success());
    last["binding"].as_object_mut().unwrap().remove("session");
    f.review_run(&last, "clean", 3);
    assert!(prompt().contains("Read the whole diff") && !prompt().contains("drain answers early"));
}

#[test]
fn full_and_focused_patches_include_ignored_submodule_pins() {
    let f = Fixture::reviewer();
    fs::create_dir(f.src.join("dep")).unwrap();
    fs::write(
        f.src.join(".gitmodules"),
        "[submodule \"dep\"]\npath = dep\nurl = ../dep\nignore = all\n",
    )
    .unwrap();
    f.git.run(&f.src, ["add", ".gitmodules"]).unwrap();
    f.git
        .run(&f.src, ["config", "diff.submodule", "log"])
        .unwrap();
    let pin = |oid: &str| {
        f.git
            .run(
                &f.src,
                ["update-index", "--add", "--cacheinfo", "160000", oid, "dep"],
            )
            .unwrap();
        f.git.run(&f.src, ["commit", "-qm", "pin"]).unwrap();
        f.head()
    };
    let old = f.head();
    let main = pin(&old);
    f.git
        .run(&f.src, ["push", "-q", "origin", "HEAD:main"])
        .unwrap();
    fs::write(f.root.join("task-main"), &main).unwrap();
    let earlier = pin(&main);
    let check = |before: &str, after: &str| {
        let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
        assert!(
            prompt.contains(&format!("-Subproject commit {before}")),
            "{prompt}"
        );
        assert!(
            prompt.contains(&format!("+Subproject commit {after}")),
            "{prompt}"
        );
    };
    let first = f.review("review", "findings");
    f.review_run(&first, "findings", 0);
    check(&old, &main);
    pin(&earlier);
    let mut second = f.review("review", "clean");
    second["notes"][0]["note"]["body"]["review"] =
        json!({"round":2,"earlier":earlier,"earlier_scope":[main,null]});
    f.review_run(&second, "clean", 1);
    check(&main, &earlier);
}

#[test]
fn hidden_changes_and_unfinished_operations_refuse_review() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    for flag in ["assume-unchanged", "skip-worktree"] {
        f.git
            .run(&f.src, ["update-index", &format!("--{flag}"), "file"])
            .unwrap();
        fs::write(f.src.join("file"), "hidden").unwrap();
        let r = f.checked_review(&req, "prep-failed");
        assert!(r["why"].as_str().unwrap().contains(flag));
        fs::write(f.src.join("file"), "first").unwrap();
        f.git
            .run(&f.src, ["update-index", &format!("--no-{flag}"), "file"])
            .unwrap();
    }
    let dir = f
        .git
        .run(&f.src, ["rev-parse", "--absolute-git-dir"])
        .unwrap();
    for state in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ] {
        let path = Path::new(dir.trim()).join(state);
        fs::write(&path, format!("{}\n", f.head())).unwrap();
        let r = f.checked_review(&req, "prep-failed");
        assert_eq!(r["why"], "Git operation in progress", "{state}");
        fs::remove_file(path).unwrap();
    }
    assert!(f.cap.runs().is_empty());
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

/// The locks that roles keeps, by their stems after the task's key.
fn lock(f: &Fixture, name: &str) -> fs::File {
    let dir = f.root.join("state/hgl-ai/roles");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("host-a=demo=12{name}"));
    fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap()
}

/// hgl-ai#8157: the author's role and its run have the task's locks meanwhile.
#[test]
fn a_review_runs_beside_the_author_s_turn_and_names_its_own() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    let author = [lock(&f, ".lock"), lock(&f, ".run.lock")];
    for held in &author {
        held.try_lock().unwrap();
    }
    fs::write(
        f.root
            .join("state/hgl-ai/roles/host-a=demo=12=read-review.lock"),
        format!("{}-and-more", req["turn_id"].as_str().unwrap()),
    )
    .unwrap();
    f.review_run(&req, "clean", 0);
    let named = std::io::read_to_string(lock(&f, "=read-review.lock")).unwrap();
    assert_eq!(named, req["turn_id"].as_str().unwrap());
    assert_eq!(std::io::read_to_string(&author[0]).unwrap(), "");
}

#[test]
fn two_turns_of_one_reviewer_exclude_each_other() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    let other = lock(&f, "=read-review.lock");
    other.try_lock().unwrap();
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "busy", "{r}");
    assert!(f.tree.runs().is_empty() && f.cap.runs().is_empty());
    drop(other);
    f.review_run(&req, "clean", 0);
}

/// Its run has the reader's lock and not the task's, and the next turn of the seat ends it.
#[test]
fn a_review_s_run_that_outlived_its_role_keeps_the_lock_of_its_seat() {
    let f = Fixture::reviewer();
    let mut req = f.review("review", "clean");
    let before = r#"trap 'kill "$!" || :; echo ended >run-ended; exit 1' TERM
# Its role's pipes are gone: a word on stderr would kill the shell before its trap.
exec 2>/dev/null
(echo up >started; exec cat never) &
wait"#;
    fs::write(f.root.join("before"), before).unwrap();
    let adaptor = f.root.join("bin/seat-claude");
    let reviewer = fs::read_to_string(&adaptor).unwrap();
    // In the adaptor's own shell, which cap's group has.
    fs::write(&adaptor, reviewer.replace("sh before", ". ./before")).unwrap();
    f.groups();
    f.killed_in_its_run(f.command(&req));
    fs::write(&adaptor, reviewer).unwrap();
    fs::remove_file(f.root.join("before")).unwrap();
    lock(&f, ".run.lock").try_lock().unwrap();
    assert!(lock(&f, "=read-review.run.lock").try_lock().is_err());
    let named = std::io::read_to_string(lock(&f, "=read-review.lock")).unwrap();
    assert_eq!(named, req["turn_id"].as_str().unwrap());

    req["turn_id"] = json!("20261219T110000Z-host-a-review-demo-12-1-2");
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(f.root.join("run-ended").exists());
}

/// A review whose run leaves a hidden child, which does `last` when it is told to end. Tree
/// refuses a free that comes before that.
#[cfg(target_os = "linux")]
fn leaves_a_child(last: &str) -> (Fixture, Value) {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    f.groups();
    let hidden = f.hidden(last);
    fs::write(f.root.join("child-stays"), "").unwrap();
    let after = format!("{hidden} work/demo-12/src \"$HIDDEN\" &\ncat started >up");
    fs::write(f.root.join("after"), after).unwrap();
    let r = f.turn(&req);
    assert!(f.root.join("ack").is_file() && f.root.join("run-ended").exists());
    assert_eq!(f.free.runs().len(), 1, "{r}");
    (f, r)
}

/// The next user of the tree does not look at the reader's locks.
#[cfg(target_os = "linux")]
#[test]
fn what_is_left_of_a_review_s_run_ends_before_the_tree_is_freed() {
    let (_f, r) = leaves_a_child(":");
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(find(&r, "evt.roles.receipt").is_some());
}

#[cfg(target_os = "linux")]
#[test]
fn an_edit_that_the_end_of_a_review_s_run_makes_loses_the_receipt() {
    let (f, r) = leaves_a_child(r#"echo late >"$1/file""#);
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["failure"]["why"], "dirty review checkout");
    assert!(find(&r, "evt.roles.receipt").is_none());
    assert_eq!(fs::read_to_string(f.src.join("file")).unwrap(), "late\n");
}

/// Nothing is known of what is left, so the receipt and the tree both stay.
#[cfg(target_os = "linux")]
#[test]
fn a_review_whose_run_cannot_be_settled_keeps_the_tree_and_sends_no_receipt() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    f.groups();
    fs::write(f.root.join("child-stays"), "").unwrap();
    let after = r#"rm "$HIDDEN/cgroup.events" && mkdir "$HIDDEN/cgroup.events""#;
    fs::write(f.root.join("after"), after).unwrap();
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "failed", "{r}");
    let why = r["failure"]["why"].as_str().unwrap();
    assert!(why.contains("the run of this turn may go on"), "{why}");
    assert!(find(&r, "evt.roles.receipt").is_none());
    assert!(f.free.runs().is_empty());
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
    names(&r, "missing review receipt", &[&again(&req)]);
}

/// hgl-ai#8336: the coordinator gives the reviewer its note again once that is over.
#[test]
fn a_reviewer_is_blocked_only_with_what_it_waits_for() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    fs::remove_file(f.root.join("receipt")).unwrap();
    fs::write(
        f.root.join("before"),
        "if hgl-ai note send --kind blocked --body Waits. >bad 2>&1; then exit 1; fi\n\
         hgl-ai note send --kind blocked --waits-for other#7 --body Waits. >ack\n",
    )
    .unwrap();
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    let blocked = find(&r, "evt.roles.blocked").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(
        blocked["body"]["waits_for"],
        json!([{"issue":{"repo":"other","issue":7}}])
    );
    assert_eq!(
        blocked["about"], req["notes"][0]["note"]["env"]["about"],
        "{r}"
    );
}

#[test]
fn reviewer_cannot_grant_the_task_as_its_session_or_publish_after_a_lost_release() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    for path in [
        "work/demo-12",
        "shared/.git/worktrees/src",
        "shared/.git/objects",
        "shared",
    ] {
        fs::write(f.root.join("session"), path).unwrap();
        let r = f.checked_review(&req, "failed");
        assert_eq!(
            r["failure"]["why"],
            "reviewer session overlaps the task tree"
        );
    }
    assert!(f.cap.runs().is_empty());
    let req = f.review("review", "clean");
    f.free.answer("read-error.json").unwrap();
    let r = f.checked_review(&req, "failed");
    assert_eq!(r["run"]["result_ok"], true);
    assert!(r["failure"]["why"].as_str().unwrap().contains("tree free"));
}

fn detach(f: &Fixture) {
    f.git.run(&f.src, ["checkout", "--detach", "-q"]).unwrap();
    let mut made =
        contract("tree/cmd.tree.make.v1.examples/ok/reviewer-at-head.json")["result"].take();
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
fn a_moved_main_keeps_the_delta_and_a_pinned_base_stays_pinned() {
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
            prompt.contains(&format!("Main moved from {old} to {new}"))
                && prompt.contains("+fixed")
                && prompt.contains("-first")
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

/// The step that asks for the review of `req` again.
fn again(req: &Value) -> String {
    let about = &req["notes"][0]["note"]["env"]["about"];
    format!(
        "`hgl-ai coordinator override step demo#12 review --pr {} --head {} --reason TEXT`",
        about["pr"],
        about["head"].as_str().unwrap()
    )
}

/// The landing of the change of `req` without the answer that no step asks for.
fn merge(req: &Value) -> String {
    let about = &req["notes"][0]["note"]["env"]["about"];
    format!(
        "`hgl-ai land override merge demo#{} {} --reason TEXT`",
        about["pr"],
        about["head"].as_str().unwrap()
    )
}

#[test]
fn first_round_keeps_run_proof_but_retries_fresh() {
    for (outcome, ok) in [("failed", true), ("quota", false)] {
        let f = Fixture::reviewer();
        let mut req = f.review("review", "clean");
        fs::rename(f.root.join("receipt"), f.root.join("saved")).unwrap();
        if !ok {
            f.run.answer("claude-quota.json").unwrap();
        }
        let result = f.checked_review(&req, outcome);
        if ok {
            names(&result, "missing review receipt", &[&again(&req)]);
        }
        assert_eq!(result["run"]["result_ok"], ok);
        assert_eq!(result["run"]["session"], "claude-opus-5-5-[review-demo#12]");
        assert!(find(&result, "evt.roles.run").is_some());
        req["binding"]["session"] = result["run"]["session"].clone();
        req["notes"][0]["note"]["env"]["id"] = json!("note-retry");
        req["notes"][0]["seq"] = json!(116030);
        req["turn_id"] = json!("20261219T110000Z-host-a-review-demo-12-1-2");
        fs::rename(f.root.join("saved"), f.root.join("receipt")).unwrap();
        f.run.answer("codex-ok.json").unwrap();
        let retried = f.review_run(&req, "clean", 1);
        assert_eq!(retried["run"]["session"], result["run"]["session"]);
        let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
        assert!(prompt.contains("Read the whole diff") && prompt.contains("Task thread"));
    }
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

/// hgl-ai#2988: a stacked change that merged main has two merge bases with it once its
/// predecessor landed.
#[test]
fn a_full_review_with_two_merge_bases_shows_only_the_changes_own_work() {
    for conflict in [false, true] {
        let f = Fixture::reviewer();
        let git = |args: &[&str]| f.git.run(&f.src, args).unwrap();
        let commit = |file: &str, text: &str| {
            fs::write(f.src.join(file), text).unwrap();
            git(&["add", file]);
            git(&["commit", "-qm", file]);
        };
        let main = fs::read_to_string(f.root.join("task-main")).unwrap();
        git(&["checkout", "-q", "-b", "landing", &main]);
        commit("moved", "main moved\n");
        git(&["checkout", "-q", "-b", "first", &main]);
        commit("landed", "predecessor\n");
        // The task's branch: on its predecessor, with the main of before the landing.
        git(&["checkout", "-q", "q12-fix"]);
        git(&["reset", "-q", "--hard", "first"]);
        git(&["merge", "-q", "--no-edit", "landing"]);
        commit("file", "this change\n");
        git(&["push", "-q", "--force", "origin", "q12-fix"]);
        git(&["checkout", "-q", "landing"]);
        git(&["merge", "-q", "--no-ff", "--no-edit", "first"]);
        if conflict {
            commit("file", "another change\n");
        }
        git(&["push", "-q", "origin", "landing:main"]);
        fs::write(f.root.join("task-main"), git(&["rev-parse", "HEAD"]).trim()).unwrap();
        git(&["checkout", "-q", "q12-fix"]);
        let bases = git(&["merge-base", "--all", "landing", "q12-fix"]);
        assert_eq!(bases.lines().count(), 2);

        f.checked_review(&f.review("review", "clean"), "clean");
        let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
        assert!(prompt.contains("more than one merge base"), "{prompt}");
        assert!(prompt.contains("+this change"), "{prompt}");
        for other in ["predecessor", "main moved"] {
            assert!(!prompt.contains(other), "{prompt}");
        }
        assert_eq!(prompt.contains("conflict markers in file."), conflict);
        assert_eq!(prompt.contains("+<<<<<<<"), conflict, "{prompt}");
    }
}

/// hgl-ai#2993: Git takes a file for text unless it has a NUL byte.
#[test]
fn a_change_with_a_latin1_line_is_reviewed_and_the_prompt_names_the_file() {
    let f = Fixture::reviewer();
    fs::write(f.src.join("latin"), b"caf\xe9\n").unwrap();
    f.git.run(&f.src, ["add", "latin"]).unwrap();
    f.change("caf\u{e9}");
    f.checked_review(&f.review("review", "clean"), "clean");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("+caf\u{fffd}\n"), "{prompt}");
    assert!(prompt.contains("+caf\u{e9}\n"), "{prompt}");
    assert!(
        prompt.contains("not UTF-8") && prompt.contains(" in b/latin.\n"),
        "{prompt}"
    );
}

#[test]
fn a_new_version_of_a_file_is_shown_as_its_changes() {
    let f = Fixture::reviewer();
    let git = |args: &[&str]| f.git.run(&f.src, args).unwrap();
    let main = fs::read_to_string(f.root.join("task-main")).unwrap();
    let lines = |changed: &str| {
        let line = |i| match i {
            50 => format!("{changed}\n"),
            _ => format!("line {i} of the schema\n"),
        };
        (0..100).map(line).collect::<String>()
    };
    git(&["checkout", "-q", "-b", "landing", &main]);
    fs::write(f.src.join("v1"), lines("as it was")).unwrap();
    git(&["add", "v1"]);
    git(&["commit", "-qm", "v1"]);
    git(&["push", "-q", "origin", "landing:main"]);
    fs::write(f.root.join("task-main"), git(&["rev-parse", "HEAD"]).trim()).unwrap();
    git(&["checkout", "-q", "q12-fix"]);
    git(&["merge", "-q", "--no-edit", "landing"]);
    fs::write(f.src.join("v2"), lines("as it is now")).unwrap();
    git(&["add", "v2"]);
    f.change("this change");
    f.checked_review(&f.review("review", "clean"), "clean");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    for part in [
        "copy from v1\n",
        "copy to v2\n",
        "-as it was\n",
        "+as it is now\n",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    assert!(!prompt.contains("line 10 of the schema"), "{prompt}");
}

/// The text of a deleted file is left out of a long diff only, and the reviewer is told.
#[test]
fn a_long_change_only_names_the_files_that_it_deletes() {
    for (lines, named) in [(100, false), (4000, true)] {
        let f = Fixture::reviewer();
        let git = |args: &[&str]| f.git.run(&f.src, args).unwrap();
        let main = fs::read_to_string(f.root.join("task-main")).unwrap();
        git(&["checkout", "-q", "-b", "landing", &main]);
        let text: String = (0..lines)
            .map(|i| format!("line {i} of the old way\n"))
            .collect();
        fs::write(f.src.join("old"), text).unwrap();
        git(&["add", "old"]);
        git(&["commit", "-qm", "old"]);
        git(&["push", "-q", "origin", "landing:main"]);
        fs::write(f.root.join("task-main"), git(&["rev-parse", "HEAD"]).trim()).unwrap();
        git(&["checkout", "-q", "q12-fix"]);
        git(&["merge", "-q", "--no-edit", "landing"]);
        git(&["rm", "-q", "old"]);
        f.change("this change");
        f.checked_review(&f.review("review", "clean"), "clean");
        let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
        assert!(prompt.contains("deleted file mode"), "{prompt}");
        assert_eq!(prompt.contains("is only named here"), named);
        assert_eq!(prompt.contains("line 10 of the old way"), !named);
        assert!(prompt.contains("this change"));
    }
}
