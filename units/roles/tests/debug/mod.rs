//! hgl-ai#5371: a debugger's turn in the task's debug tree, with the bridge played.
use super::prepared::{ARGS, accept, serve};
use super::relay::Taken;
use super::*;
use std::net::TcpListener;

const RUN: &str = "20261218-170500-9c2e41";
const BUILD: &str = "20261218-164657-83181b";
const ASK: &str = "evt-0034-7c1e";
const KEY: &str = "host-b=demo=12=debug";

fn of_run() -> Value {
    contract("roles/cmd.roles.turn.v2.examples/ok/debug-first-turn.json")["request"].take()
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
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        let (forge, to) = (f.forge.to_str().unwrap(), src.to_str().unwrap());
        f.git.run(&f.root, ["clone", "-q", forge, to]).unwrap();
        f.git
            .run(&src, ["checkout", "-q", "--detach", "origin/q12-fix"])
            .unwrap();
        script(
            &f.root.join("bin/seat-claude"),
            r#"
if [ "$1" = where ]; then exec location/program "$@"; fi
[ "$HGL_AI_ROLE" = debugger ]
[ -z "${HGL_AI_NOTE_ROUTES_READY:-}" ]
[ "$1" = run ] && [ "$8" = --cwd ]
cat >prompt
echo trial >>"$9/file"
echo new >"$9/left"
mkdir -p "$9/dep"
echo new >"$9/dep/left"
for kind in receipt signoff blocked done debug write-tests; do
    if hgl-ai note send --kind $kind --body no >"no-$kind" 2>&1; then exit 1; fi
done
if hgl-ai note send --kind ready --headline Sooner. --body no >no-ready 2>&1; then exit 1; fi
if hgl-ai ask --title T --priority p2 --question Q >no-ask 2>&1; then exit 1; fi
if hgl-ai roles merge-again >no-merge 2>&1; then exit 1; fi
if [ -f before ]; then sh before; fi
if [ ! -f silent ]; then
    echo "Cause: a race." | hgl-ai note send --kind report --ask evt-0034-7c1e --body-file - --json >ack
    if hgl-ai note send --kind report --body again >no-second 2>&1; then exit 1; fi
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

    /// Run `req` with the records that it reads.
    fn debugs(&self, req: &Value) -> Value {
        let first = |bridge: &TcpListener| {
            if req["notes"][0]["note"]["body"]["run"].is_string() {
                let run = json!({"id":RUN,"repo":"demo","build":BUILD});
                gives(bridge, &format!("doc.tester.run.{RUN}"), &run);
            }
            gives(bridge, &format!("doc.builder.build.{BUILD}"), &self.built());
            let prepared = serve(bridge, accept).unwrap();
            assert_eq!(prepared["writes"], false);
            assert_eq!(prepared["start_head"], json!(self.head()));
        };
        self.while_held_with(req, &ARGS, first, |_| {})
    }

    /// Nothing of the run is left in the tree, and none of it went to the forge.
    fn as_before(&self, refs: &str) {
        let src = self.debug_src();
        let args = ["status", "--porcelain", "--untracked-files=all"];
        assert_eq!(self.git.run(&src, args).unwrap(), "");
        assert_eq!(fs::read_to_string(src.join("file")).unwrap(), "built");
        assert_eq!(fs::read_dir(src.join("dep")).unwrap().count(), 0);
        assert_eq!(self.git.run(&self.forge, ["show-ref"]).unwrap(), refs);
    }
}

#[test]
fn a_debugger_reports_to_the_asker_and_leaves_nothing_else() {
    for (req, field, work) in [(of_run(), "run", RUN), (of_build(), "build", BUILD)] {
        let f = Fixture::debugger();
        let refs = f.git.run(&f.forge, ["show-ref"]).unwrap();
        let r = f.debugs(&req);
        assert_eq!(r["outcome"], "clean", "{r}");
        assert!(r.get("round_end").is_none() && r.get("handoff").is_none());
        assert!(r.get("why").is_none(), "{r}");
        f.as_before(&refs);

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

        let report = find(&r, "note.report").unwrap();
        let asker = &req["notes"][0]["note"]["body"]["asker"];
        assert_eq!(&report["to"], asker);
        let mut body = json!({"of":"debug","ask":ASK,"text":"Cause: a race.\n"});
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
        assert!(prompt.contains(work) && prompt.contains(&f.head()));
    }
}

#[test]
fn a_debugger_without_a_report_fails_and_its_tree_is_put_back() {
    let f = Fixture::debugger();
    fs::write(f.root.join("silent"), "").unwrap();
    let refs = f.git.run(&f.forge, ["show-ref"]).unwrap();
    let r = f.debugs(&of_run());
    assert_eq!(r["outcome"], "failed", "{r}");
    names(&r, "gave no report", &[]);
    assert!(find(&r, "note.report").is_none() && find(&r, "evt.roles.done").is_none());
    f.as_before(&refs);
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
    names(&r, "is not of this task", &[]);
    assert!(f.copy.runs().is_empty() && f.cap.runs().is_empty());
}

#[test]
fn what_a_killed_turn_left_is_taken_out_by_the_owed_round_end() {
    let f = Fixture::debugger();
    let refs = f.git.run(&f.forge, ["show-ref"]).unwrap();
    let src = f.debug_src();
    fs::write(src.join("file"), "trial").unwrap();
    fs::write(src.join("left"), "new").unwrap();
    let mut req = of_run();
    let user = json!({"kind":"turn","seat":req["seat"],"turn":req["turn_id"]});
    let state = f.root.join("state/hgl-ai/roles");
    fs::create_dir_all(&state).unwrap();
    let kept = json!({"user":user,"src":src,"git":null,"open":true});
    fs::write(state.join(format!("{KEY}.json")), kept.to_string()).unwrap();

    req["turn_id"] = json!("20261218T181000Z-host-b-debug-demo-12-1-2");
    req.as_object_mut().unwrap().remove("notes");
    req["owed"] = json!({"turn":"evt-1"});
    for _ in 0..2 {
        let r = f.turn(&req);
        assert_eq!(r["outcome"], "clean", "{r}");
        let end = json!({"turn":"evt-1","head":f.head(),"commits":[],"pushed":true});
        assert_eq!(r["owed_end"], end);
        f.as_before(&refs);
    }
    // The second time nothing was left to free.
    assert_eq!(f.free.runs().len(), 1);
    assert_eq!(f.free.runs()[0]["request"]["user"], user);
    assert!(f.cap.runs().is_empty() && f.copy.runs().is_empty());
}
