//! hgl-ai#5371, hgl-ai#5394: a debugger's turns in the task's debug tree, from the ask to the
//! report, with the bridge played.
use super::prepared::{ARGS, accept, serve};
use super::relay::Taken;
use super::*;
use sha2::{Digest as _, Sha256};
use std::net::TcpListener;

const RUN: &str = "20261218-170500-9c2e41";
const BUILD: &str = "20261218-164657-83181b";
const ASK: &str = "evt-0034-7c1e";
const KEY: &str = "host-b=demo=12=debug";

fn of_run() -> Value {
    contract("roles/cmd.roles.turn.v3.examples/ok/debug-first-turn.json")["request"].take()
}

fn of_build() -> Value {
    let mut req = of_run();
    let body = req["notes"][0]["note"]["body"].as_object_mut().unwrap();
    body.remove("run");
    body.insert("build".into(), json!(BUILD));
    req
}

/// Answer the read of `doc` with `value`.
fn gives(bridge: &TcpListener, doc: &str, value: &Value) {
    let taken = Taken::next(bridge);
    assert_eq!(taken.1["read"], json!({ "doc": doc }));
    taken.answer(&json!({"ok":{"revision":3,"value":value}}).to_string());
}

impl Fixture {
    /// With the debug tree at a pushed commit, which has a file and a submodule.
    fn debugger() -> Self {
        let f = Self::new();
        let pin = format!("160000,{},dep", f.head());
        f.git
            .run(&f.src, ["update-index", "--add", "--cacheinfo", &pin])
            .unwrap();
        f.change("built");
        let src = f.debug_src();
        fs::create_dir_all(src.parent().unwrap().join("build")).unwrap();
        let (forge, to) = (f.forge.to_str().unwrap(), src.to_str().unwrap());
        f.git.run(&f.root, ["clone", "-q", forge, to]).unwrap();
        f.git
            .run(&src, ["checkout", "-q", "--detach", "origin/q12-fix"])
            .unwrap();
        // Keep the free player's request recording, with a reply for the debug tree.
        let free = f.root.join("free/program");
        fs::rename(&free, free.with_file_name("played")).unwrap();
        script(
            &free,
            &format!(
                r#"
free/played "$@" >debug-released || {{ cat debug-released; exit 1; }}
if [ -f debug-free-answer ]; then
    cat debug-free-answer
else
    sed 's/host-a=demo=12=gate/{KEY}/' debug-released
fi
"#,
            ),
        );
        script(
            &f.root.join("bin/seat-claude"),
            r#"
if [ "$1" = where ]; then exec location/program "$@"; fi
[ "$HGL_AI_ROLE" = debugger ]
[ -z "${HGL_AI_NOTE_ROUTES_READY:-}" ]
[ "$1" = run ] && [ "$8" = --cwd ]
cat >prompt
if [ ! -f still ]; then echo trial >>"$9/file"; fi
echo new >"$9/left"
mkdir -p "$9/dep"
echo new >"$9/dep/left"
for kind in receipt signoff blocked done debug write-tests; do
    if hgl-ai note send --kind $kind --body no >"no-$kind" 2>&1; then exit 1; fi
done
if hgl-ai note send --kind ready --headline Sooner. --body no >no-ready 2>&1; then exit 1; fi
if hgl-ai ask --title T --priority p2 --question Q >no-ask 2>&1; then exit 1; fi
if hgl-ai roles merge-again >no-merge 2>&1; then exit 1; fi
if hgl-ai roles run-tests --steps unit >no-tests 2>&1; then exit 1; fi
if hgl-ai roles run-build --times 3 >no-times 2>&1; then exit 1; fi
if [ -f before ]; then sh before; fi
if [ -f big ]; then cp big "$9/big"; fi
if [ -f build ]; then
    hgl-ai roles run-build $(cat build) --json >build-ack
    if hgl-ai roles run-build >no-build 2>&1; then exit 1; fi
    if hgl-ai note send --kind report --body early >no-second 2>&1; then exit 1; fi
elif [ ! -f silent ]; then
    echo "Cause: a race." | hgl-ai note send --kind report --ask evt-0034-7c1e --body-file - --json >ack
    if hgl-ai note send --kind report --body again >no-second 2>&1; then exit 1; fi
    if hgl-ai roles run-build >no-build 2>&1; then exit 1; fi
fi
exec run/program "$@"
"#,
        );
        f
    }

    fn debug_src(&self) -> PathBuf {
        self.root.join("work/demo-12-debug/src")
    }

    /// The record of the build, at the commit of the task's branch.
    fn built(&self) -> Value {
        let mut doc = contract("builder/doc.builder.build.v2.examples/ok/ready-worker.json");
        doc["id"] = json!(BUILD);
        doc["status"] = json!("fail");
        doc["head"] = json!(self.head());
        doc["asked"]["request"]["env"]["about"]["issue"] = json!(12);
        doc
    }

    /// Run `req`, the first turn of its ask, with the records that it reads.
    fn debugs(&self, req: &Value) -> Value {
        self.debugs_from(req, &self.head(), true)
    }

    /// Run `req` with the tree at `start`. `reads`: this host does not know the ask yet.
    fn debugs_from(&self, req: &Value, start: &str, reads: bool) -> Value {
        let first = |bridge: &TcpListener| {
            if reads {
                let notes = [&req["history"][0], &req["notes"][0]["note"]];
                let mut asks = notes.iter().filter(|n| n["env"]["kind"] == "note.debug");
                if asks.next().unwrap()["body"]["run"].is_string() {
                    let run = json!({"id":RUN,"repo":"demo","build":BUILD});
                    gives(bridge, &format!("doc.tester.run.{RUN}"), &run);
                }
                gives(bridge, &format!("doc.builder.build.{BUILD}"), &self.built());
            }
            let prepared = serve(bridge, accept).unwrap();
            assert_eq!(prepared["writes"], false);
            assert_eq!(prepared["start_head"], json!(start));
        };
        // Those of an earlier turn of the same fixture.
        for name in ["held", "go"] {
            let _ = fs::remove_file(self.root.join(name));
        }
        self.while_held_with(req, &ARGS, first, |_| {})
    }

    /// The commit of the ask's probe branch on the forge. The tree stands there, and nothing
    /// that is in no commit is left in it.
    fn tried(&self) -> String {
        let src = self.debug_src();
        let git = |dir: &Path, args: &[&str]| self.git.run(dir, args).unwrap().trim().to_owned();
        let args = ["status", "--porcelain", "--untracked-files=all"];
        assert_eq!(git(&src, &args), "");
        assert_eq!(fs::read_dir(src.join("dep")).unwrap().count(), 0);
        assert_eq!(git(&src, &["branch", "--list", "probe/*"]), "");
        let head = git(
            &self.forge,
            &["rev-parse", &format!("refs/heads/{}", branch())],
        );
        assert_eq!(git(&src, &["rev-parse", "HEAD"]), head);
        // The task's branch has none of it.
        assert_eq!(git(&self.forge, &["rev-parse", "q12-fix"]), self.head());
        head
    }
}

/// The probe branch of the ask.
fn branch() -> String {
    let digest = format!("{:x}", Sha256::digest(ASK));
    format!("probe/q12-debug-{}", &digest[..12])
}

/// The turn that brings the result of a test run.
fn answered() -> Value {
    let mut v = of_run();
    v["turn_id"] = json!("20261218T181000Z-host-b-debug-demo-12-1-2");
    let mut note = contract("roles/note.test.v1.examples/ok/ready-pass.json");
    service::sent(&mut note);
    note["env"]["about"] = json!({"repo":"demo","issue":12});
    note["body"]["purpose"] = json!("custom");
    note["body"]["kind"] = json!("custom");
    v["notes"][0]["note"] = note;
    v
}

#[test]
fn a_debugger_reports_to_the_asker_with_its_probe_branch() {
    for (req, field, work) in [(of_run(), "run", RUN), (of_build(), "build", BUILD)] {
        let f = Fixture::debugger();
        let r = f.debugs(&req);
        assert_eq!(r["outcome"], "clean", "{r}");
        assert!(r.get("why").is_none(), "{r}");
        let head = f.tried();
        assert_eq!(
            r["round_end"],
            json!({"head":head,"branch":"probe","commits":[head],"pushed":true})
        );
        assert_eq!(r["handoff"]["role"]["head"], head);
        assert_eq!(r["record"]["can_write"], false);
        // The branch has the edits of the tree and no file of the submodule.
        let show = |path: &str| f.git.run(&f.forge, ["show", &format!("{head}:{path}")]);
        assert_eq!(show("file").unwrap(), "builttrial\n");
        assert_eq!(show("left").unwrap(), "new\n");

        let user = json!({"kind":"turn","seat":req["seat"],"turn":req["turn_id"]});
        assert_eq!(
            f.copy.runs()[0]["request"],
            json!({"task":{"repo":"demo","issue":12},"purpose":"debug","user":user,
                "from_build":BUILD,"at":f.head()})
        );
        assert!(f.tree.runs().is_empty());
        assert_eq!(f.free.runs()[0]["request"], json!({"key":KEY,"user":user}));
        let cap = f.cap.runs();
        let args = cap[0]["args"].as_array().unwrap();
        assert!(args.windows(2).any(|w| w == ["--profile", "debugger"]));
        let src = json!(f.debug_src());
        assert!(args.windows(2).any(|w| w[0] == "--writable" && w[1] == src));
        // The build output to read and run, and a terminal for the program that is debugged.
        let build = json!(f.debug_src().with_file_name("build"));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--readable" && w[1] == build)
        );
        assert!(args.contains(&json!("--terminal")), "{args:?}");

        let report = find(&r, "note.report").unwrap();
        let asker = &req["notes"][0]["note"]["body"]["asker"];
        assert_eq!(&report["to"], asker);
        let mut body = json!({"of":"debug","ask":ASK,"text":"Cause: a race.\n",
            "branch":branch(),"head":head});
        body[field] = json!(work);
        assert_eq!(report["body"], body);
        let done = find(&r, "evt.roles.done").unwrap();
        assert_eq!(done["body"]["for"], "debug");
        for message in [report, done] {
            assert_eq!(message["body"]["ask"], ASK);
            assert_eq!(message["about"]["ask"], ASK);
        }
        // The report, the done and the usage: no Ready, no receipt and no build.
        assert_eq!(r["messages"].as_array().unwrap().len(), 3, "{r}");
        let ack = read(f.root.join("ack"));
        let sent = json!({"args":["--kind","report","--ask",ASK,"--body-file","-","--json"],
            "result":ack,"exit":0});
        let errors = check("cmd.roles.note-send.v1", &sent);
        assert!(errors.is_empty(), "{errors:?}");
        for kind in ["ready", "receipt", "blocked", "done", "ask"] {
            let said = fs::read_to_string(f.root.join(format!("no-{kind}"))).unwrap();
            assert!(said.contains("one report and nothing else"), "{said}");
        }
        let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
        for part in [work, &f.head(), &branch(), "roles run-build"] {
            assert!(prompt.contains(part), "{part}: {prompt}");
        }
    }
}

#[test]
fn a_debugger_without_an_answer_fails_and_its_edits_are_kept() {
    let f = Fixture::debugger();
    fs::write(f.root.join("silent"), "").unwrap();
    let r = f.debugs(&of_run());
    assert_eq!(r["outcome"], "failed", "{r}");
    names(&r, "gave no report", &[]);
    assert_eq!(r["round_end"]["pushed"], true);
    assert!(find(&r, "note.report").is_none() && find(&r, "evt.roles.done").is_none());
    f.tried();
    assert_eq!(f.free.runs().len(), 1);
}

#[test]
fn a_build_of_another_task_starts_no_run() {
    let f = Fixture::debugger();
    let mut other = f.built();
    other["asked"]["request"]["env"]["about"]["issue"] = json!(13);
    let first = |bridge: &TcpListener| {
        gives(bridge, &format!("doc.builder.build.{BUILD}"), &other);
    };
    let r = f.while_held_with(&of_build(), &ARGS, first, |_| panic!("a run"));
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    names(&r, "does not show that it is of this task", &[]);
    assert!(f.copy.runs().is_empty() && f.cap.runs().is_empty());
}

/// The turn that settles a debt alone.
fn owed_alone() -> Value {
    let mut req = of_run();
    req["turn_id"] = json!("20261218T181000Z-host-b-debug-demo-12-1-2");
    req.as_object_mut().unwrap().remove("notes");
    req["owed"] = json!({"turn":"evt-1"});
    req
}

impl Fixture {
    /// The tree and the role's record as a killed turn leaves them, and its request to tree.
    fn killed(&self) -> Value {
        let src = self.debug_src();
        fs::write(src.join("file"), "trial").unwrap();
        fs::write(src.join("left"), "new").unwrap();
        let req = of_run();
        let user = json!({"kind":"turn","seat":req["seat"],"turn":req["turn_id"]});
        self.git
            .run(&src, ["switch", "-q", "-c", &branch()])
            .unwrap();
        let place = src.parent().unwrap();
        let stamp = json!({"seat":"debug-demo#12","family":"claude","model":"claude-opus-5-5"});
        let journal = json!({ "stamp": stamp }).to_string();
        fs::write(place.join("work.json"), journal).unwrap();
        let ask = json!({"task":{"repo":"demo","issue":12},"purpose":"debug","user":user,
            "from_build":BUILD,"at":self.head()});
        let state = self.root.join("state/hgl-ai/roles");
        fs::create_dir_all(&state).unwrap();
        let work = json!({"note":req["notes"][0]["note"],
            "at":{"from_build":BUILD,"at":self.head()},
            "tested":{"head":self.head(),"unit":"demo"},"owes":self.head(),"binding":1});
        let kept = json!({"ask":ask,"src":src,"git":null,"dir":place,"open":true,"work":work});
        fs::write(self.record_file(), kept.to_string()).unwrap();
        ask
    }

    fn record_file(&self) -> PathBuf {
        self.root.join(format!("state/hgl-ai/roles/{KEY}.json"))
    }

    /// Tree's `command` refuses with `answer`.
    fn refuses(&self, command: &str, answer: &Value) {
        let file = self.root.join(format!("{command}-answer"));
        fs::write(file, answer.to_string()).unwrap();
    }

    /// Tree lists the debug tree with `user`.
    fn listed(&self, user: Option<&Value>) {
        let mut list = contract("tree/cmd.tree.list.v1.examples/ok/main-and-copies.json");
        let rows = list["result"].as_array_mut().unwrap();
        let row = rows.iter_mut().find(|row| row["key"] == KEY).unwrap();
        if let Some(user) = user {
            row["user"] = user.clone();
        }
        let errors = check("cmd.tree.list.v1", &list);
        assert!(errors.is_empty(), "{errors:?}");
        fs::write(self.root.join("list-answer"), list["result"].to_string()).unwrap();
    }

    /// A debt for which nothing had to be pushed, with the forge at `head`.
    fn paid(&self, head: &str) -> Value {
        json!({"turn":"evt-1","head":head,"branch":"probe","commits":[],"pushed":true})
    }
}

#[test]
fn what_a_killed_turn_left_is_pushed_by_the_owed_round_end() {
    // Tree gives the copy again, or says that it has edits, or another command holds the
    // place's lock for that moment alone.
    for refused in [None, Some("not-clean"), Some("in-use")] {
        let f = Fixture::debugger();
        let ask = f.killed();
        if let Some(code) = refused {
            f.refuses("copy", &json!({"code":code,"error":"no copy"}));
            f.listed(Some(&ask["user"]));
        }
        let r = f.turn(&owed_alone());
        assert_eq!(r["outcome"], "clean", "{refused:?}: {r}");
        if refused.is_some() {
            let calls = fs::read_to_string(f.root.join("tree-lists")).unwrap();
            assert_eq!(calls, "tree list --no-size --json\n");
        }
        let head = f.tried();
        assert_ne!(head, f.head());
        let mut paid = f.paid(&head);
        paid["commits"] = json!([head]);
        paid["committed"] = json!(head);
        assert_eq!(r["owed_end"], paid);
        assert_eq!(r["handoff"]["role"]["head"], head);
        let r = f.turn(&owed_alone());
        assert_eq!(r["outcome"], "clean", "{refused:?}: {r}");
        assert_eq!(r["owed_end"], f.paid(&head));
        // The second time nothing was left to free.
        assert_eq!(f.free.runs().len(), 1);
        assert_eq!(f.free.runs()[0]["request"]["user"], ask["user"]);
        if refused.is_none() {
            assert_eq!(f.copy.runs().len(), 1);
            assert_eq!(f.copy.runs()[0]["request"], ask);
        }
        assert!(f.cap.runs().is_empty());
    }
}

#[test]
fn a_tree_that_the_dead_turn_is_not_known_to_have_is_left_alone() {
    let f = Fixture::debugger();
    f.killed();
    let turn = |code: &str| {
        f.refuses("copy", &json!({"code":code,"error":"no copy"}));
        let r = f.turn(&owed_alone());
        // The files are there still, and nobody's claim was ended.
        let file = fs::read_to_string(f.debug_src().join("file")).unwrap();
        assert_eq!(file, "trial", "{code}");
        assert!(f.debug_src().join("left").exists() && f.free.runs().is_empty());
        (r, read(f.record_file())["open"] == true)
    };
    // Nobody is named. That is no proof, whatever kept tree from giving the copy.
    f.listed(None);
    let (r, open) = turn("in-use");
    assert_eq!(r["outcome"], "busy", "{r}");
    assert!(open && r.get("owed_end").is_none());
    let (r, open) = turn("not-clean");
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    names(
        &r,
        "nobody is known to have",
        &["tree remove host-b=demo=12 "],
    );
    assert!(open && r.get("owed_end").is_none());
    // Another user has it: the dead turn owes nothing there.
    f.listed(Some(&json!({"kind":"build","build":BUILD})));
    let (r, open) = turn("in-use");
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(r["owed_end"], f.paid(&f.head()));
    assert!(!open);
}

#[test]
fn a_tree_that_is_not_given_back_leaves_the_round_end_owed() {
    let req = of_run();
    let user = json!({"kind":"turn","seat":req["seat"],"turn":req["turn_id"]});
    let busy = |holder: Value| json!({"code":"in-use","error":"another user holds the tree","holder":holder});
    let unconfirmed = format!("tree free did not confirm release of {KEY}");
    for (answer, refusal) in [
        (
            json!({"key":"host-a=demo=12","freed":true}),
            unconfirmed.as_str(),
        ),
        (json!({"key":KEY}), unconfirmed.as_str()),
        (
            json!({"code":"in-use","error":"another command holds the place lock"}),
            "in-use",
        ),
        (busy(json!({})), "in-use"),
        (
            busy(json!({"kind":"turn","seat":req["seat"],"turn":"invalid"})),
            "in-use",
        ),
        (busy(user.clone()), "in-use"),
    ] {
        let f = Fixture::debugger();
        let success = f.root.join("debug-free-answer");
        if refusal == "in-use" {
            f.refuses("free", &answer);
        } else {
            fs::write(&success, answer.to_string()).unwrap();
        }
        let r = f.debugs(&req);
        assert_eq!(r["outcome"], "failed", "{answer}: {r}");
        names(&r, "the debug tree is not given back", &[]);
        assert!(find(&r, "note.report").is_some() && find(&r, "evt.roles.done").is_some());
        // The edits are on the forge all the same, and the report says where.
        let head = f.tried();
        assert_eq!(find(&r, "note.report").unwrap()["body"]["head"], head);
        let end = json!({"head":head,"branch":"probe","commits":[head],"pushed":false,
            "refusal":refusal});
        assert_eq!(r["round_end"], end);
        assert_eq!(r["handoff"]["role"]["owed"], true);
        assert_eq!(read(f.record_file())["open"], true);

        if refusal == "in-use" {
            fs::remove_file(f.root.join("free-answer")).unwrap();
        }
        fs::write(&success, json!({"key":KEY,"freed":false}).to_string()).unwrap();
        let r = f.turn(&owed_alone());
        assert_eq!(r["owed_end"], f.paid(&head), "{r}");
        assert_eq!(read(f.record_file())["open"], false);
        assert_eq!(
            f.free.runs().last().unwrap()["request"],
            json!({"key":KEY,"user":user})
        );
    }

    let f = Fixture::debugger();
    f.refuses("free", &busy(json!({"kind":"build","build":BUILD})));
    let r = f.debugs(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(r["round_end"]["pushed"], true);
    assert_eq!(r["round_end"]["head"], f.tried());
    assert_eq!(read(f.record_file())["open"], false);
}

#[test]
fn a_debt_with_no_record_is_paid_by_the_next_ask() {
    let f = Fixture::debugger();
    let r = f.turn(&owed_alone());
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    names(&r, "nothing is known of the debug tree", &["tree reopen"]);
    let mut req = of_run();
    req["owed"] = json!({"turn":"evt-1"});
    let r = f.debugs(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(r["owed_end"], f.paid(&f.head()));
    assert_eq!(r["round_end"]["head"], f.tried());
}

#[test]
fn a_build_of_the_edits_starts_the_next_turn_which_reports() {
    let f = Fixture::debugger();
    fs::write(f.root.join("build"), "--tests unit --times 3").unwrap();
    let r = f.debugs(&of_run());
    assert_eq!(r["outcome"], "clean", "{r}");
    let head = f.tried();
    let built = f.built();
    let sent = find(&r, "req.builder.run").unwrap();
    let body = &sent["body"];
    assert_eq!(sent["about"], json!({"repo":"demo","issue":12}));
    assert_eq!(
        (&body["purpose"], &body["head"], &body["tree"]),
        (&json!("iterate"), &json!(head), &json!(KEY))
    );
    assert_eq!(body["test"], json!({"steps":["unit"],"times":3}));
    assert_eq!(
        (&body["unit"], &body["platform"]),
        (&built["unit"], &built["platform"])
    );
    assert!(body.get("for").is_none());
    assert!(find(&r, "note.report").is_none() && find(&r, "evt.roles.done").is_none());
    assert_eq!(read(f.root.join("build-ack"))["deferred"], true);
    let build = body["id"].as_str().unwrap().to_owned();
    // The tree is free for the builder.
    assert_eq!(f.free.runs().len(), 1);

    // The answer goes on from the edits, and reads no record again.
    fs::remove_file(f.root.join("build")).unwrap();
    let r = f.debugs_from(&answered(), &head, false);
    assert_eq!(r["outcome"], "clean", "{r}");
    let asked = f.copy.runs().last().unwrap()["request"].clone();
    assert_eq!(
        (&asked["at"], &asked["from_build"]),
        (&json!(head), &json!(BUILD))
    );
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains(&build) && prompt.contains("your edits so far"));
    let next = f.tried();
    assert_ne!(next, head);
    assert_eq!(r["round_end"]["commits"], json!([next]));
    let report = find(&r, "note.report").unwrap();
    assert_eq!(report["to"], of_run()["notes"][0]["note"]["body"]["asker"]);
    assert_eq!(
        (&report["body"]["ask"], &report["body"]["run"]),
        (&json!(ASK), &json!(RUN))
    );
    assert_eq!(report["body"]["head"], next);
    assert!(find(&r, "evt.roles.done").is_some() && find(&r, "req.builder.run").is_none());
}

#[test]
fn a_custom_build_is_against_the_build_that_was_tested() {
    let f = Fixture::debugger();
    fs::write(f.root.join("build"), "--custom --tests unit").unwrap();
    let r = f.debugs(&of_run());
    assert_eq!(r["outcome"], "clean", "{r}");
    let body = &find(&r, "req.builder.run").unwrap()["body"];
    assert_eq!(
        (&body["purpose"], &body["for"]),
        (&json!("custom"), &json!(BUILD))
    );
    assert_eq!(body["test"], json!({"steps":["unit"],"times":1}));
}

#[test]
fn a_refused_push_keeps_the_report_and_the_next_turn_pays_it() {
    let f = Fixture::debugger();
    f.shut();
    fs::write(f.root.join("big"), vec![0u8; 5_000_001]).unwrap();
    let r = f.debugs(&of_run());
    assert_eq!(r["outcome"], "failed", "{r}");
    names(&r, "the edits are not on the forge", &[]);
    assert_eq!(r["round_end"]["pushed"], false);
    assert_eq!(r["handoff"]["role"]["owed"], true);
    let body = &find(&r, "note.report").unwrap()["body"];
    assert!(body.get("branch").is_none() && body.get("head").is_none());
    let text = body["text"].as_str().unwrap();
    assert!(text.starts_with("Cause: a race.") && text.contains("not pushed"));
    assert!(text.contains("the branch lacks them"), "{text}");
    // The tree stays with the turn, so nobody loses the commit.
    assert!(f.free.runs().is_empty());
    let left = r["round_end"]["head"].as_str().unwrap().to_owned();

    // The same ask comes again, and goes on from those edits. This run makes none.
    f.open();
    fs::remove_file(f.root.join("big")).unwrap();
    fs::write(f.root.join("still"), "").unwrap();
    let mut again = of_run();
    again["turn_id"] = json!("20261218T181000Z-host-b-debug-demo-12-1-2");
    again["owed"] = json!({"turn":"evt-1"});
    let r = f.debugs_from(&again, &left, false);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(
        (&r["owed_end"]["head"], &r["owed_end"]["pushed"]),
        (&json!(left), &json!(true))
    );
    assert_eq!(r["owed_end"]["committed"], left);
    // The commit is of the owed round end alone, and not of this turn's own.
    assert_eq!(r["round_end"]["commits"], json!([]));
    assert!(r["record"].get("end_head").is_none(), "{r}");
    assert_eq!(f.tried(), left);
    assert_eq!(find(&r, "note.report").unwrap()["body"]["head"], left);
    // The files went in the turn before, and this one is still told.
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("Files of your last turn were refused"));
}

/// What the size limit refuses is refused at each try, so the round end drops it.
#[test]
fn a_refused_file_is_dropped_and_its_build_is_not_asked_for() {
    let f = Fixture::debugger();
    fs::write(f.root.join("big"), vec![0u8; 5_000_001]).unwrap();
    fs::write(f.root.join("build"), "").unwrap();
    let r = f.debugs(&of_run());
    assert_eq!(r["outcome"], "failed", "{r}");
    names(&r, "no build was asked for", &[]);
    assert!(find(&r, "req.builder.run").is_none());
    let head = f.tried();
    assert!(!f.debug_src().join("big").exists());

    // The next try is told, and a report says it of its own files.
    fs::remove_file(f.root.join("build")).unwrap();
    let r = f.debugs_from(&of_run(), &head, false);
    assert_eq!(r["outcome"], "clean", "{r}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("Files of your last turn were refused"));
    let body = &find(&r, "note.report").unwrap()["body"];
    let text = body["text"].as_str().unwrap();
    assert!(text.contains("the branch lacks them"), "{text}");
    assert_eq!(body["head"], f.tried());
}

/// Another host has nothing of the ask but the request's history and handoff.
#[test]
fn a_worker_that_moved_goes_on_with_its_edits() {
    let f = Fixture::debugger();
    fs::write(f.root.join("build"), "").unwrap();
    let r = f.debugs(&of_run());
    assert_eq!(r["outcome"], "clean", "{r}");
    let body = &find(&r, "req.builder.run").unwrap()["body"];
    assert!(body.get("test").is_none());
    let head = f.tried();
    fs::remove_file(f.record_file()).unwrap();
    fs::remove_file(f.root.join("build")).unwrap();

    let mut next = answered();
    next["binding"]["number"] = json!(2);
    next["history"] = json!([of_run()["notes"][0]["note"]]);
    next["handoff"] = json!({"revision":1,"record":r["handoff"]});
    let r = f.debugs_from(&next, &head, true);
    assert_eq!(r["outcome"], "clean", "{r}");
    let report = &find(&r, "note.report").unwrap()["body"];
    assert_eq!((&report["ask"], &report["run"]), (&json!(ASK), &json!(RUN)));
    assert_eq!(report["head"], f.tried());
}
