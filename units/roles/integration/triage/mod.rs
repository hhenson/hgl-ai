//! hgl-ai#4555, hgl-ai#8826: a triage pass over one repository's issues, with the bridge
//! played. Its turn has no topic, so the bridge gives no `--prepared-v1`.
use super::ended::HOLD;
use super::prepared::{TOKEN, Wake};
use super::relay::{Taken, answer, error};
use super::*;
use std::{
    io::BufReader,
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

struct Done {
    ended: Arc<AtomicBool>,
    _wake: Wake,
}

impl Drop for Done {
    fn drop(&mut self) {
        self.ended.store(true, Ordering::SeqCst);
    }
}

pub const PLAIN: [&str; 3] = ["--request", "request", "--json"];
const COUNT: &str = "1 bundle, 4 members, 2 closed, 3 left alone.\n";

/// Answer the pre-pass `req.forge.find` calls (open list with one new issue `#99`, empty
/// closed bundles, and whole issue `#99`) on a played bridge listener.
pub fn answer_prepass(bridge: &TcpListener) {
    let open = json!({
        "issues": [{
            "repo": "demo",
            "issue": 99,
            "title": "Sample new issue",
            "state": "open",
            "labels": ["unit:roles"],
            "created_at": "20261225T150000Z",
            "updated_at": "20261225T150000Z"
        }],
        "as_of": "20261225T150000Z"
    });
    let closed = json!({"issues": [], "as_of": "20261225T150000Z"});
    let whole = json!({
        "issue": {
            "repo": "demo",
            "issue": 99,
            "title": "Sample new issue",
            "state": "open",
            "labels": ["unit:roles"],
            "created_at": "20261225T150000Z",
            "updated_at": "20261225T150000Z",
            "texts": [{"by": "v3-forge", "at": "20261225T150000Z", "text": "Ready-made body of #99."}]
        },
        "as_of": "20261225T150000Z"
    });
    for value in [open, closed, whole] {
        let taken = Taken::next(bridge);
        assert_eq!(taken.1["send"]["kind"], "req.forge.find", "{}", taken.1);
        let ok = json!({"id": "req-prepass", "state": "done", "value": value});
        taken.answer(&json!({"ok": ok}).to_string());
    }
}

/// Serve `doc.rules`, `doc.state.task.*`, `req.forge.find`, and `req.forge.write` on a played
/// bridge listener until `ended` says the role finished and a wake connection arrives
/// (hgl-ai#6134).
fn serve_triage(
    listener: &TcpListener,
    ended: impl Fn() -> bool,
    mut handle: impl FnMut(&Value) -> Value,
) {
    loop {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        if line.is_empty() {
            if ended() {
                return;
            }
            continue;
        }
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["token"], TOKEN);
        let answer = match request["read"]["doc"].as_str() {
            Some("doc.rules") => json!({"ok":{"revision":7,"value":{"context":{}}}}),
            _ => handle(&request),
        };
        writeln!(stream, "{answer}").unwrap();
    }
}

fn default_find_reply(request: &Value) -> Value {
    if request["read"]["doc"]
        .as_str()
        .is_some_and(|d| d.starts_with("doc.state.task."))
    {
        return json!({"ok":{"missing":true}});
    }
    let body = &request["send"]["body"];
    let value = if body.get("issue").is_some() {
        json!({
            "issue": {
                "repo": "demo",
                "issue": 99,
                "title": "Sample new issue",
                "state": "open",
                "labels": ["unit:roles"],
                "created_at": "20261225T050000Z",
                "updated_at": "20261225T050000Z",
                "texts": [{"by": "v3-forge", "at": "20261225T050000Z", "text": "Ready-made body of #99."}]
            },
            "as_of": "20261225T060000Z"
        })
    } else if body["state"] == "closed" {
        json!({"issues": [], "as_of": "20261225T060000Z"})
    } else {
        json!({
            "issues": [{
                "repo": "demo",
                "issue": 99,
                "title": "Sample new issue",
                "state": "open",
                "labels": ["unit:roles"],
                "created_at": "20261225T050000Z",
                "updated_at": "20261225T050000Z"
            }],
            "as_of": "20261225T060000Z"
        })
    };
    json!({"ok":{"id":"req-triage","state":"done","value":value}})
}

/// The played adaptor. Its run is the seat's: it reads its directory and gives its count.
const SEAT: &str = r#"
case "$1" in
where)
    mkdir -p sessions/impl-demo-12.2
    exec location/program "$@" ;;
forget)
    cp "$3" forgotten
    # From a run on, where the test says so.
    if [ -f stuck ] && [ -f prompt ]; then
        echo '{"error":"the session is stuck"}'
        exit 1
    fi
    echo '{"forgotten":true}'
    exit ;;
esac
[ "$1" = run ] && [ "$6" = --binding ] && [ "$8" = --cwd ]
[ "$HGL_AI_ROLE" = triage ]
[ -z "${HGL_AI_NOTE_ROUTES_READY:-}" ]
cp "$7" actual-binding
ls -A "$9" >files
cat "$9/code" >code
printf '%s' "$9" >cwd
cat >prompt
if [ -f before ]; then sh before; fi
if [ -f count ]; then hgl-ai note send --kind done --body-file count --json >sent; fi
exec run/program "$@"
"#;

impl Fixture {
    /// The host's clone is older than the forge's `main`.
    pub fn triage() -> Self {
        let f = Self::new();
        script(
            &f.root.join("bin/seat-claude"),
            &format!("root='{}'{HOLD}\n{SEAT}", f.root.display()),
        );
        fs::write(f.root.join("count"), COUNT).unwrap();
        let (forge, clone) = (f.forge.to_str().unwrap(), f.root.join("clones/demo"));
        fs::create_dir_all(clone.parent().unwrap()).unwrap();
        let args = ["clone", "-q", "--bare", forge, clone.to_str().unwrap()];
        f.git.run(&f.root, args).unwrap();
        fs::write(f.src.join("code"), "of main\n").unwrap();
        f.git.run(&f.src, ["add", "code"]).unwrap();
        f.git.run(&f.src, ["commit", "-q", "-m", "code"]).unwrap();
        f.git
            .run(&f.src, ["push", "-q", "origin", "HEAD:main"])
            .unwrap();
        let settings = f.root.join("config/hgl-ai");
        fs::create_dir_all(&settings).unwrap();
        let table = format!(
            "[tree]\nwork_root = {:?}\n[roles]\nbundle_least = 3\nbundle_most = 6\n",
            f.root
        );
        fs::write(settings.join("host.toml"), table).unwrap();
        f
    }

    /// The request as the bridge writes it for the contract's example `name`.
    pub fn pass(&self, name: &str) -> Value {
        let mut req = assign();
        let all = req.as_object_mut().unwrap();
        for key in ["create", "thread"] {
            all.remove(key);
        }
        req["binding"].as_object_mut().unwrap().remove("number");
        req["turn_id"] = json!("20261225T060004Z-host-a-triage-7c1e");
        req["role"] = json!("triage");
        req["seat"] = json!({"kind":"control","name":"triage"});
        req["target"] = json!({"kind":"inbox"});
        req["topics"] = json!([]);
        req["notes"][0]["note"] =
            contract(&format!("roles/note.triage.v1.examples/ok/{name}.json"));
        req
    }

    fn passed(&self, req: &Value) -> Value {
        let turn = |mut role: Command| {
            let output = role.output().unwrap();
            self.checked(req, &PLAIN, output)
        };
        self.with_rules(req, turn)
    }

    /// Run the role of `req` by `turn`, with a bridge serving rules and a default open issue.
    fn with_rules(&self, req: &Value, turn: impl FnOnce(Command) -> Value) -> Value {
        self.with_bridge(req, default_find_reply, turn)
    }

    /// Run the role of `req` by `turn`, with a custom bridge request handler.
    fn with_bridge(
        &self,
        req: &Value,
        handle: impl FnMut(&Value) -> Value + Send,
        turn: impl FnOnce(Command) -> Value,
    ) -> Value {
        let bridge = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = bridge.local_addr().unwrap();
        let ended = Arc::new(AtomicBool::new(false));
        let flag = ended.clone();
        thread::scope(|s| {
            s.spawn(|| serve_triage(&bridge, || flag.load(Ordering::SeqCst), handle));
            let _done = Done {
                ended,
                _wake: Wake(address),
            };
            turn(self.bridged(req, &bridge, &PLAIN))
        })
    }

    fn kept(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap()
    }

    /// No tree, no round end, no handoff, and these messages.
    fn no_task(&self, r: &Value, kinds: &[&str]) {
        assert!(self.tree.runs().is_empty() && self.free.runs().is_empty());
        for key in ["round_end", "owed_end", "handoff"] {
            assert!(r.get(key).is_none(), "{key}: {r}");
        }
        let sent = r["messages"].as_array().unwrap();
        let named: Vec<_> = sent.iter().map(|m| m["kind"].as_str().unwrap()).collect();
        assert_eq!(named, kinds, "{r}");
        for message in sent {
            assert_eq!(message["about"], json!({"repo":"demo"}));
        }
        for key in ["task", "binding", "start_head"] {
            assert!(r["record"].get(key).is_none(), "{key}: {r}");
        }
        assert_eq!(r["record"]["can_write"], false);
        assert_eq!(r["record"]["role"], "triage");
    }
}

#[test]
fn a_pass_reads_main_as_the_forge_has_it_and_gives_its_count() {
    let f = Fixture::triage();
    let req = f.pass("daily");
    let r = f.passed(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.no_task(&r, &["evt.roles.run", "evt.roles.done"]);
    let done = find(&r, "evt.roles.done").unwrap();
    assert_eq!(done["body"], json!({"text":COUNT}));

    // The files alone, at the forge's commit, which the older clone still lacks.
    assert_eq!(f.kept("files"), "code\n");
    assert_eq!(f.kept("code"), "of main\n");
    assert!(!Path::new(&f.kept("cwd")).exists());
    let head = f.head();
    let clone = f.root.join("clones/demo");
    assert!(!f.git.check(&clone, ["cat-file", "-e", &head]).unwrap());
    let prompt = f.kept("prompt");
    for part in [
        head.as_str(),
        "started by `daily`",
        "20261224T060002Z",
        "3 issues were opened since then",
        "Start with 3 to 6 issues",
        "hgl-ai issues close",
        "Sample new issue",
        "Ready-made body of #99.",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }

    // The seat's sandbox, with the session alone to write, which is then forgotten.
    let binding = json!({"seat":req["seat"],"number":1});
    assert_eq!(read(f.root.join("actual-binding")), binding);
    let cap = f.cap.runs();
    let args = cap[0]["args"].as_array().unwrap();
    assert!(args.windows(2).any(|w| w == ["--profile", "seat"]));
    assert_eq!(args.iter().filter(|a| *a == "--writable").count(), 1);
    let runs = f.run.runs();
    let args = runs[0]["args"].as_array().unwrap();
    assert!(args.windows(2).any(|w| w == ["--serves", "triage"]));
    assert!(!args.iter().any(|a| a == "--resume"));
    assert_eq!(
        read(f.root.join("forgotten")),
        json!({"account":req["binding"]["account"],"binding":binding})
    );

    // A second pass with the same unchanged issue #99 remembers it was left alone and finishes
    // automatically without launching the model.
    let r2 = f.passed(&req);
    assert_eq!(r2["outcome"], "clean", "{r2}");
    f.no_task(&r2, &["evt.roles.done"]);
    assert_eq!(f.run.runs().len(), 1);
}

#[test]
fn a_pass_performs_mechanical_cleanup_before_starting_the_model() {
    let f = Fixture::triage();
    let req = f.pass("daily");
    let writes = Arc::new(Mutex::new(Vec::<Value>::new()));
    let writes_seen = writes.clone();
    let r = f.with_bridge(
        &req,
        move |request| {
            if let Some(doc) = request["read"]["doc"].as_str() {
                if doc == "doc.state.task.demo.30" {
                    return json!({"ok":{"revision":3,"value":{
                        "repo":"demo","issue":30,"folded":{"place":1,"id":"e1"},
                        "landed":{"place":2},"pr":{"number":300},
                        "closed_at":"2026-12-25T05:00:00Z"
                    }}});
                }
                return json!({"ok":{"missing":true}});
            }
            if request["send"]["kind"] == "req.forge.write" {
                let body = request["send"]["body"].clone();
                writes_seen.lock().unwrap().push(body.clone());
                let op = body["op"].as_str().unwrap_or_default();
                let value = match op {
                    "close_issue" => json!({"op":"close_issue","key":body["key"],"closed":true}),
                    "post_comment" => json!({"op":"post_comment","key":body["key"],"outcome":"posted"}),
                    _ => json!({"op":op,"key":body["key"]}),
                };
                return json!({"ok":{"id":"req-w","state":"done","value":value}});
            }
            let body = &request["send"]["body"];
            let value = if let Some(issue) = body.get("issue") {
                match issue["number"].as_u64() {
                    Some(30) => json!({
                        "issue": {
                            "repo":"demo","issue":30,"title":"Landed bundle","state":"closed",
                            "labels":["bundle"],"created_at":"20261224T000000Z","updated_at":"20261225T050000Z",
                            "texts":[{"by":"v3-forge","at":"20261224T000000Z","text":"- #31 — member fix\n"}]
                        },
                        "as_of":"20261225T060000Z"
                    }),
                    Some(300) => json!({
                        "issue": {
                            "repo":"demo","issue":300,"title":"Task #30","state":"closed",
                            "labels":[],"created_at":"20261225T040000Z","updated_at":"20261225T050000Z",
                            "texts":[{"by":"v3-forge","at":"20261225T040000Z","text":"Closes #30"}]
                        },
                        "as_of":"20261225T060000Z"
                    }),
                    Some(40) => json!({
                        "issue": {
                            "repo":"demo","issue":40,"title":"Waiting issue","state":"open",
                            "labels":["blocked"],"created_at":"20261224T000000Z","updated_at":"20261224T000000Z",
                            "texts":[{"by":"v3-forge","at":"20261224T000000Z","text":"Waits for: demo#41"}]
                        },
                        "as_of":"20261225T060000Z"
                    }),
                    Some(41) => json!({
                        "issue": {
                            "repo":"demo","issue":41,"title":"Closed dep","state":"closed",
                            "labels":[],"created_at":"20261224T000000Z","updated_at":"20261225T010000Z",
                            "texts":[{"by":"v3-forge","at":"20261224T000000Z","text":"done"}]
                        },
                        "as_of":"20261225T060000Z"
                    }),
                    _ => unreachable!("unexpected issue fetch: {body}"),
                }
            } else if body["state"] == "closed" {
                json!({
                    "issues": [{
                        "repo":"demo","issue":30,"title":"Landed bundle","state":"closed",
                        "labels":["bundle"],"created_at":"20261224T000000Z","updated_at":"20261225T050000Z"
                    }],
                    "as_of":"20261225T060000Z"
                })
            } else {
                json!({
                    "issues": [
                        {"repo":"demo","issue":31,"title":"Member fix","state":"open",
                         "labels":["bundled"],"created_at":"20261224T000000Z","updated_at":"20261224T000000Z"},
                        {"repo":"demo","issue":40,"title":"Waiting issue","state":"open",
                         "labels":["blocked"],"created_at":"20261224T000000Z","updated_at":"20261224T000000Z"}
                    ],
                    "as_of":"20261225T060000Z"
                })
            };
            json!({"ok":{"id":"req-f","state":"done","value":value}})
        },
        |mut role| {
            let output = role.output().unwrap();
            f.checked(&req, &PLAIN, output)
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    let writes = writes.lock().unwrap();
    assert!(
        writes
            .iter()
            .any(|w| w["op"] == "close_issue" && w["number"] == 31)
    );
    assert!(
        writes
            .iter()
            .any(|w| w["op"] == "remove_label" && w["number"] == 40 && w["label"] == "blocked")
    );
    let prompt = f.kept("prompt");
    assert!(
        prompt.contains("closed member #31 of landed bundle #30 (PR #300)"),
        "{prompt}"
    );
    assert!(prompt.contains("removed `blocked` from #40"), "{prompt}");
}

#[test]
fn a_pass_finds_and_writes_through_its_bridge() {
    let f = Fixture::triage();
    let req = f.pass("new-issues");
    let r = f.while_held_with(
        &req,
        &PLAIN,
        |bridge| {
            super::lines::rules(bridge, &json!({}));
            answer_prepass(bridge);
        },
        |held| {
            let send = |kind: &str, body: Value| json!({"send":{"kind":kind,"body":body}});
            let write = |op: &str| {
                send(
                    "req.forge.write",
                    json!({"op":op,"key":"k-1","repo":"demo","number":31}),
                )
            };
            let mut foreign = write("close_issue");
            foreign["send"]["body"]["repo"] = json!("example-repo");
            // Refused here: the bridge next takes the requests below.
            for (asked, why) in [
                (write("set_dependency"), "may not set_dependency"),
                (write("rename_label"), "may not rename_label"),
                (foreign, "writes to demo alone"),
                (
                    send("req.rules.set", json!({})),
                    "may not send req.rules.set",
                ),
                (send("evt.roles.done", json!({})), "hgl-ai note send"),
            ] {
                let refused = error(held.ask(asked));
                assert!(refused.contains(why), "{refused}");
            }
            // Each request and result is one of the version that the bridge sends for triage.
            let example =
                |id: &str, name: &str| contract(&format!("forge/{id}.examples/ok/{name}.json"));
            let (find, write) = ("req.forge.find.v2", "req.forge.write.v3");
            let (found, written) = ("forge-find-result.v2", "forge-write-result.v2");
            let mut label_gone = example(written, "label-added");
            // A key names one write, so the removal has its own.
            label_gone["op"] = json!("remove_label");
            label_gone["key"] = json!("tri-1:2385:risk-gone");
            for (id, name, op, result, value) in [
                (find, "list", None, found, example(found, "list")),
                (find, "issue", None, found, example(found, "issue")),
                (
                    write,
                    "create-issue",
                    None,
                    written,
                    example(written, "issue-created"),
                ),
                (
                    write,
                    "comment",
                    None,
                    written,
                    example(written, "comment-posted"),
                ),
                (
                    write,
                    "add-label",
                    None,
                    written,
                    example(written, "label-added"),
                ),
                (
                    write,
                    "add-label",
                    Some("remove_label"),
                    written,
                    label_gone,
                ),
                (
                    write,
                    "close-issue",
                    None,
                    written,
                    example(written, "issue-closed"),
                ),
            ] {
                let mut whole = example(id, name);
                if id == write {
                    whole["body"]["repo"] = json!("demo");
                }
                if let Some(op) = op {
                    whole["body"]["op"] = json!(op);
                    whole["body"]["key"] = value["key"].clone();
                }
                let body = whole["body"].take();
                let stream = held.ask(send(whole["env"]["kind"].as_str().unwrap(), body));
                let taken = held.taken();
                whole["body"] = taken.1["send"]["body"].clone();
                assert_eq!(whole["env"]["kind"], taken.1["send"]["kind"]);
                for (id, value) in [(id, &whole), (result, &value)] {
                    let errors = check(id, value);
                    assert!(errors.is_empty(), "{id} {name}: {errors:?}");
                }
                if id == write {
                    assert_eq!(value["key"], whole["body"]["key"], "{name}");
                    assert_eq!(value["op"], whole["body"]["op"], "{name}");
                }
                let ok = json!({"id":"req-0101-7c1e","state":"done","value":value});
                let reply = json!({ "ok": ok }).to_string();
                taken.answer(&reply);
                assert_eq!(answer(stream), format!("{reply}\n"));
            }
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    f.no_task(&r, &["evt.roles.run", "evt.roles.done"]);
}

#[test]
fn a_pass_sends_its_count_alone_and_fails_without_it() {
    let f = Fixture::triage();
    let mut before = String::from("set -e\n");
    for command in [
        "note send --kind blocked --body stuck",
        "note send --kind ready --headline Sooner. --body done",
        "ask withdraw q-01234567",
    ] {
        before += &format!("if hgl-ai {command} >bad 2>&1; then exit 1; fi\n");
        before += "grep -q 'its count alone' bad\n";
    }
    fs::write(f.root.join("before"), &before).unwrap();
    let r = f.passed(&f.pass("daily"));
    assert_eq!(r["outcome"], "clean", "{r}");
    f.no_task(&r, &["evt.roles.run", "evt.roles.done"]);

    // Remove saved memory so the second run launches the model and tests missing count.
    let _ = fs::remove_dir_all(f.root.join("state/hgl-ai/roles/triage"));
    fs::remove_file(f.root.join("count")).unwrap();
    let r = f.passed(&f.pass("daily"));
    assert_eq!(r["outcome"], "failed", "{r}");
    assert!(r["failure"].get("task").is_none(), "{r}");
    f.no_task(&r, &["evt.roles.run"]);
}

#[test]
fn a_pass_without_the_files_of_main_runs_nothing() {
    let f = Fixture::triage();
    // The note names a repository that this host has no clone of.
    let r = f.passed(&f.pass("first-pass"));
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    let why = r["why"].as_str().unwrap();
    assert!(why.contains("no clone of example-repo"), "{why}");
    f.no_task(&r, &[]);

    // Nor does the clone's older `main` stand in for the forge's.
    fs::rename(&f.forge, f.root.join("away.git")).unwrap();
    let r = f.passed(&f.pass("daily"));
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    f.no_task(&r, &[]);
    assert!(f.cap.runs().is_empty() && f.run.runs().is_empty());
}

#[test]
fn a_pass_needs_its_bridge() {
    let f = Fixture::triage();
    let output = f.command(&f.pass("daily")).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(f.cap.runs().is_empty());
}

#[test]
fn a_pass_whose_session_is_not_forgotten_is_not_clean() {
    let f = Fixture::triage();
    let req = f.pass("daily");
    fs::write(f.root.join("stuck"), "").unwrap();
    let r = f.passed(&req);
    assert_eq!(r["outcome"], "failed", "{r}");
    let why = r["failure"]["why"].as_str().unwrap();
    assert!(why.contains("the session is stuck"), "{why}");
    f.no_task(&r, &["evt.roles.run"]);

    // The next pass has the same binding, so it does not run over what is left.
    let r = f.passed(&req);
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    let why = r["why"].as_str().unwrap();
    assert!(why.contains("the session is stuck"), "{why}");
    f.no_task(&r, &[]);
    assert_eq!(f.run.runs().len(), 1);

    fs::remove_file(f.root.join("stuck")).unwrap();
    assert_eq!(f.passed(&req)["outcome"], "clean");
}

#[test]
fn an_end_while_the_session_is_forgotten_gives_no_count() {
    let f = Fixture::triage();
    let req = f.pass("daily");
    for name in ["hold", "started"] {
        f.fifo(name);
    }
    // From the run on, so that the wait is that of the `forget` after it.
    fs::write(f.root.join("before"), "echo forget >hold-on\n").unwrap();
    let r = f.with_rules(&req, |role| f.end_command(&req, role));
    f.no_task(&r, &["evt.roles.run"]);
    assert_eq!(f.run.runs().len(), 1);

    fs::remove_file(f.root.join("before")).unwrap();
    assert_eq!(f.passed(&req)["outcome"], "clean");
}
