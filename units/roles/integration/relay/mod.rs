//! hgl-ai#3671, hgl-ai#4456: a run reaches its bridge through the turn's endpoint. The test
//! plays the bridge, and the command that the run would type.
use super::prepared::{ARGS, TOKEN, accept, serve};
use super::*;
use std::{
    io::Read as _,
    net::{Shutdown, TcpListener, TcpStream},
    os::fd::OwnedFd,
    process::Child,
    thread,
};

const DOC: &str = "doc.state.task.demo.12";

/// The run of a turn, held at its start until the test lets it go on.
pub struct Held {
    bridge: TcpListener,
    pub env: String,
    address: String,
    token: String,
}

/// What the bridge took: its connection, with the request still to answer.
pub struct Taken(TcpStream, pub Value);

impl Taken {
    /// Answer with the line `reply`, which the contract has.
    pub fn answer(mut self, reply: &str) {
        let read: Value = serde_json::from_str(reply).unwrap();
        let record = json!({"request":self.1,"reply":read});
        let errors = check("cmd.bridge.relay.v2", &record);
        assert!(errors.is_empty(), "{errors:?} {record}");
        self.0.write_all(reply.as_bytes()).unwrap();
        self.0.write_all(b"\n").unwrap();
    }
}

impl Taken {
    /// The next request at `bridge`, with the bridge's own token.
    pub fn next(bridge: &TcpListener) -> Self {
        let (stream, _) = bridge.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["token"], TOKEN);
        Self(stream, request)
    }
}

impl Held {
    /// Give the endpoint one line, as a command does.
    fn give(&self, token: &str, asked: Value) -> TcpStream {
        let mut line = asked;
        line["token"] = json!(token);
        let mut stream = TcpStream::connect(&self.address).unwrap();
        writeln!(stream, "{line}").unwrap();
        stream
    }
    pub fn ask(&self, asked: Value) -> TcpStream {
        self.give(&self.token, asked)
    }
    /// Start `hgl-ai issue new` as the run would.
    pub fn issue(&self, args: &[&str]) -> Child {
        self.command(&["issue", "new"], args)
    }
    /// Start the command `words` as the run would, with its environment alone.
    pub(super) fn command(&self, words: &[&str], args: &[&str]) -> Child {
        let env = self.env.lines().filter_map(|l| l.split_once('='));
        Command::new(program())
            .args(words)
            .args(args)
            .env_clear()
            .envs(env)
            // As an adaptor sets it for the processes of its run.
            .env("HGL_AI_TURN", "seat-claude-0001")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }
    /// The next request that reaches the bridge, with the bridge's own token.
    pub fn taken(&self) -> Taken {
        Taken::next(&self.bridge)
    }
}

/// Everything until the endpoint closes the connection.
pub fn answer(mut stream: TcpStream) -> String {
    let mut line = String::new();
    stream.read_to_string(&mut line).unwrap();
    line
}

/// Close the listener so that the next connection is refused. A child that another test starts
/// has a copy of it until its `exec`, and the system would go on accepting for that copy.
/// The shutdown is of the socket itself. macOS has none for a listener, and only closes it.
fn stop_listening(listener: TcpListener) {
    let _ = TcpStream::from(OwnedFd::from(listener)).shutdown(Shutdown::Both);
}

pub fn error(stream: TcpStream) -> String {
    let line = answer(stream);
    assert!(!line.contains(TOKEN), "{line}");
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert!(reply.get("unknown").is_none(), "{line}");
    reply["error"].as_str().unwrap().to_owned()
}

pub fn read_doc() -> Value {
    json!({"read":{"doc":DOC}})
}

pub fn send(kind: &str) -> Value {
    json!({"send":{"kind":kind,"body":{"id":"20261218-170511-b07e42","step":"unit"},
        "about":{"repo":"demo","issue":12}}})
}

/// A writing turn reads its claimed branch first; these fixtures have no branch document.
fn no_claimed_branch(bridge: &TcpListener) {
    let read = Taken::next(bridge);
    assert_eq!(read.1["read"], json!({"doc":"doc.forge.branch.demo.12"}));
    read.answer(r#"{"ok":{"missing":true}}"#);
}

impl Fixture {
    /// Run the bound turn `req`, and `test` while its run waits.
    pub fn while_held(&self, req: &Value, test: impl FnOnce(Held)) -> Value {
        self.held(req, &ARGS, test)
    }

    /// The same with the arguments `args`. Only a bound turn prepares.
    pub fn held(&self, req: &Value, args: &[&str], test: impl FnOnce(Held)) -> Value {
        let accepts = |bridge: &TcpListener| {
            if args == ARGS {
                assert!(serve(bridge, accept).is_some());
            } else {
                super::lines::rules(bridge, &json!({}));
            }
        };
        self.while_held_with(req, args, accepts, test)
    }

    /// The same, where `first` answers what the turn asks before its run.
    pub fn while_held_with(
        &self,
        req: &Value,
        args: &[&str],
        first: impl FnOnce(&TcpListener),
        test: impl FnOnce(Held),
    ) -> Value {
        for name in ["held", "go"] {
            self.fifo(name);
        }
        // The run says that it has started, and goes on at a line.
        let before = "env >run-env\necho held >held\nread -r line <go\n";
        fs::write(self.root.join("before"), before).unwrap();
        // Open for both, so that neither end waits for the other to open.
        let open = |name: &str| {
            let mut both = fs::File::options();
            both.read(true).write(true);
            both.open(self.root.join(name)).unwrap()
        };
        let (held, mut go) = (open("held"), open("go"));

        let bridge = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = bridge.local_addr().unwrap();
        let role = self
            .bridged(req, &bridge, args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Its end wakes the test, wherever that waits.
        let mut ended = held.try_clone().unwrap();
        let done = thread::spawn(move || {
            let output = role.wait_with_output().unwrap();
            ended.write_all(b"ended\n").unwrap();
            drop(TcpStream::connect(address));
            output
        });
        if req["role"] == "implementor" {
            no_claimed_branch(&bridge);
        }
        first(&bridge);
        let mut line = String::new();
        BufReader::new(held).read_line(&mut line).unwrap();
        if line == "held\n" {
            let env = fs::read_to_string(self.root.join("run-env")).unwrap();
            let get = |key: &str| {
                let value = env.lines().find_map(|l| l.strip_prefix(key));
                value.unwrap_or_default().to_owned()
            };
            test(Held {
                bridge,
                address: get("HGL_AI_RELAY="),
                token: get("HGL_AI_NOTE_TOKEN="),
                env,
            });
            go.write_all(b"go\n").unwrap();
        }
        self.checked(req, args, done.join().unwrap())
    }
}

#[test]
fn a_control_seat_s_run_reads_and_asks_through_its_bridge() {
    let f = Fixture::architect();
    let r = f.while_held(&f.signoff(), |held| {
        let bridge = held.bridge.local_addr().unwrap().to_string();
        assert!(!held.env.contains(TOKEN) && !held.env.contains(&bridge));
        let own = format!("HGL_AI_NOTE_ENDPOINT={}\n", held.address);
        assert!(held.env.contains(&own), "{}", held.env);

        // What is refused here never reaches the bridge: it next takes the read below.
        assert!(error(held.give("foreign", read_doc())).contains("token"));
        assert!(error(held.give(TOKEN, read_doc())).contains("token"));
        let refused = |kind: &str| error(held.ask(send(kind)));
        assert_eq!(
            refused("req.rules.set"),
            "the role architect may not send req.rules.set"
        );
        assert!(refused("evt.roles.signoff").contains("hgl-ai note send"));
        assert!(refused("override.forge").contains("only the operator"));
        let mut two = read_doc();
        two["list"] = json!({"prefix":"doc.state.task."});
        assert_eq!(error(held.ask(two)), "not a turn request");

        // A read is answered while a send waits, and each line comes back as it is.
        let sent = held.ask(send("req.builder.log"));
        let log = held.taken();
        assert_eq!(log.1["send"], send("req.builder.log")["send"]);
        let list = json!({"list":{"prefix":"doc.state.task."}});
        for (asked, reply) in [
            (
                read_doc(),
                r#"{"ok": {"value":{"b":1,"a":2},"revision":40}}"#,
            ),
            (read_doc(), r#"{"ok":{"missing":true}}"#),
            (list, r#"{ "ok":{"names":["doc.state.task.demo.12"]} }"#),
        ] {
            let stream = held.ask(asked.clone());
            let taken = held.taken();
            let mut whole = asked;
            whole["token"] = json!(TOKEN);
            assert_eq!(taken.1, whole);
            taken.answer(reply);
            assert_eq!(answer(stream), format!("{reply}\n"));
        }
        let unknown = r#"{"error":"no answer in time","unknown":"req-0110-7c1e"}"#;
        log.answer(unknown);
        assert_eq!(answer(sent), format!("{unknown}\n"));
    });
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(find(&r, "evt.roles.signoff").is_some());
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("hgl-ai status") && !prompt.contains("rules set"));
}

#[test]
fn a_lost_answer_is_an_error_for_a_read_and_no_line_for_a_send() {
    let f = Fixture::architect();
    let r = f.while_held(&f.signoff(), |held| {
        let read = held.ask(read_doc());
        drop(held.taken());
        assert!(error(read).contains("the bridge did not answer"));
        let sent = held.ask(send("req.tester.log"));
        drop(held.taken());
        assert_eq!(answer(sent), "");

        // Nobody listens any more, so neither was sent.
        let Held {
            bridge,
            address,
            token,
            env,
        } = held;
        let at = bridge.local_addr().unwrap().to_string();
        stop_listening(bridge);
        for asked in [read_doc(), send("req.tester.log")] {
            let mut stream = TcpStream::connect(&address).unwrap();
            let mut line = asked;
            line["token"] = json!(token);
            writeln!(stream, "{line}").unwrap();
            let why = error(stream);
            assert!(
                why.contains("nothing was sent") && !why.contains(&at),
                "{why}"
            );
        }
        assert!(env.contains("HGL_AI_RELAY="));
    });
    assert_eq!(r["outcome"], "clean", "{r}");
}

#[test]
fn a_run_without_a_bridge_has_no_relay() {
    let f = Fixture::architect();
    fs::write(f.root.join("before"), "env >run-env").unwrap();
    let r = f.turn(&f.signoff());
    assert_eq!(r["outcome"], "clean", "{r}");
    let env = fs::read_to_string(f.root.join("run-env")).unwrap();
    assert!(env.contains("HGL_AI_NOTE_ENDPOINT=") && !env.contains("HGL_AI_RELAY"));
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(!prompt.contains("hgl-ai status"));
}

const TITLE: &str = "The builder keeps its log after a restart";
const PROPOSED: [&str; 7] = [
    "--title",
    TITLE,
    "--body",
    "The log of a build is gone.",
    "--unit",
    "builder",
    "--json",
];

/// The exit and the result of an `issue new --json` that has ended, as its contract has them.
pub fn ended(command: Child, args: &[&str]) -> (i32, Value) {
    let output = command.wait_with_output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains(TOKEN), "{text}");
    let result: Value = serde_json::from_str(&text).unwrap();
    let exit = output.status.code().unwrap();
    let record = json!({"args":args,"exit":exit,"result":result});
    let errors = check("cmd.roles.issue.v1", &record);
    assert!(errors.is_empty(), "{errors:?} {record}");
    (exit, result)
}

impl Fixture {
    pub fn implementor() -> Self {
        let f = Self::new();
        f.adaptor("sh before\nexec run/program \"$@\"");
        f
    }
}

#[test]
fn a_worker_finds_and_proposes_issues_through_its_bridge() {
    let f = Fixture::implementor();
    let req = assign();
    let r = f.while_held(&req, |held| {
        assert!(!held.env.contains(TOKEN));
        // `hgl-ai issues find` is the forge unit's. This is the line that it gives.
        let find = json!({"send":{"kind":"req.forge.find","body":{"words":"drain"}}});
        let found = held.ask(find.clone());
        let taken = held.taken();
        assert_eq!(taken.1["send"], find["send"]);
        let reply = r#"{"ok":{"id":"req-1","state":"done","value":{"issues":[]}}}"#;
        taken.answer(reply);
        assert_eq!(answer(found), format!("{reply}\n"));

        // The same command again is the same write, so the forge makes no second issue.
        let mut first = Value::Null;
        for created in [true, false] {
            let command = held.issue(&PROPOSED);
            let taken = held.taken();
            let send = taken.1["send"].clone();
            assert_eq!(send["kind"], "req.forge.write");
            let body = &send["body"];
            let mut contracts = Contracts::built().unwrap();
            let errors = contracts.check_value("req.forge.write.v1", body);
            assert!(errors.is_empty(), "{errors:?} {body}");
            assert_eq!(
                *body,
                json!({"op":"create_issue","key":body["key"],"repo":"demo","title":TITLE,
                    "body":"The log of a build is gone.","labels":["unit:builder"],
                    "first_attempt":"2026-12-19T08:30:00Z"})
            );
            if created {
                first = send.clone();
            }
            assert_eq!(send, first);
            let made = json!({"op":"create_issue","key":body["key"],"number":13,"created":created});
            taken.answer(&json!({"ok":{"id":"req-2","state":"done","value":made}}).to_string());
            assert_eq!(ended(command, &PROPOSED), (0, made));
        }

        // Without --json a person reads the number.
        let command = held.issue(&PROPOSED[..6]);
        let taken = held.taken();
        let key = &taken.1["send"]["body"]["key"];
        let made = json!({"op":"create_issue","key":key,"number":13,"created":true});
        taken.answer(&json!({"ok":{"id":"req-3","state":"done","value":made}}).to_string());
        let output = command.wait_with_output().unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "demo#13\n");
    });
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("hgl-ai issues find") && prompt.contains("hgl-ai issue new"));
}

#[test]
fn a_worker_reads_a_log_through_its_bridge() {
    let logs = |held: Held| {
        let bridge = held.bridge.local_addr().unwrap().to_string();
        assert!(!held.env.contains(TOKEN) && !held.env.contains(&bridge));
        let own = format!("HGL_AI_NOTE_ENDPOINT={}\n", held.address);
        assert!(held.env.contains(&own), "{}", held.env);
        let log = r#"{"ok":{"id":"req-1","state":"done","value":{"data":"b2sK"}}}"#;
        // The service refuses a run of another task, and its reason comes back whole.
        let foreign = r#"{"ok":{"id":"req-2","state":"refused","reason":"no run of your task"}}"#;
        for kind in ["req.builder.log", "req.tester.log"] {
            for reply in [log, foreign] {
                let sent = held.ask(send(kind));
                let taken = held.taken();
                assert_eq!(taken.1["send"], send(kind)["send"]);
                taken.answer(reply);
                let got = answer(sent);
                assert_eq!(got, format!("{reply}\n"));
                assert!(!got.contains(TOKEN) && !got.contains(&bridge));
            }
        }
    };
    let f = Fixture::implementor();
    let r = f.while_held(&assign(), logs);
    assert_eq!(r["outcome"], "clean", "{r}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    for command in ["hgl-ai build log BUILD", "hgl-ai test log RUN"] {
        assert!(prompt.contains(command), "{command}: {prompt}");
    }
}

/// hgl-ai#6412: the log comes in the turn, and the turn's own messages are as without it.
#[test]
fn a_worker_that_lacks_only_a_log_gets_it_and_sends_no_note() {
    const ID: &str = "20261218-170511-b07e42";
    let f = Fixture::implementor();
    let blocked = |held: &Held, args: &[&str]| {
        let words = ["note", "send", "--kind", "blocked", "--body", "The log."];
        held.command(&words, args)
    };
    let r = f.while_held(&assign(), |held| {
        // Refused in the command, so the bridge next takes the first request below.
        let json = blocked(&held, &["--build", ID, "--json"]);
        assert_eq!(json.wait_with_output().unwrap().status.code(), Some(1));

        for (flag, kind) in [("--build", "req.builder.log"), ("--run", "req.tester.log")] {
            let command = blocked(&held, &[flag, ID]);
            let taken = held.taken();
            assert_eq!(taken.1["send"], json!({"kind":kind,"body":{"id":ID}}));
            taken.answer(r#"{"ok":{"id":"req-1","state":"done","value":{"data":"b2sK"}}}"#);
            let output = command.wait_with_output().unwrap();
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains("untrusted log excerpt"), "{text}");
            assert!(text.ends_with("\n    ok\n") || text.ends_with("\n    ok\n\n"));

            // Of another task: the service says so, and the worker has no log.
            let command = blocked(&held, &[flag, ID]);
            let foreign =
                r#"{"ok":{"id":"req-2","state":"refused","reason":"no run of your task"}}"#;
            held.taken().answer(foreign);
            let output = command.wait_with_output().unwrap();
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert!(output.stdout.is_empty(), "{output:?}");
            let why = String::from_utf8(output.stderr).unwrap();
            assert!(why.contains("no run of your task"), "{why}");
        }
    });
    assert_eq!(r["outcome"], "clean", "{r}");
    // The fixture's agent sends one note of its own.
    let blocks = |r: &Value| {
        let sent = r["messages"].as_array().unwrap().iter();
        let sent = sent.filter(|m| m["kind"] == "evt.roles.blocked");
        sent.map(|m| m["body"]["text"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(blocks(&r), ["check"], "{r}");
    f.pushed(&r);
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("--kind blocked --build BUILD"), "{prompt}");

    // A note that names no log is still the worker's word to the coordinator.
    for name in ["held", "go"] {
        fs::remove_file(f.root.join(name)).unwrap();
    }
    let mut next = assign();
    next["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
    let r = f.while_held(&next, |held| {
        let sent = blocked(&held, &[]).wait_with_output().unwrap();
        assert!(sent.status.success(), "{sent:?}");
    });
    let mut both = blocks(&r);
    both.sort_by_key(|text| text.to_string());
    assert_eq!(both, ["The log.", "check"], "{r}");
}

#[test]
fn a_worker_s_run_without_a_bridge_has_no_relay() {
    let f = Fixture::implementor();
    fs::write(f.root.join("before"), "env >run-env").unwrap();
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    let env = fs::read_to_string(f.root.join("run-env")).unwrap();
    assert!(env.contains("HGL_AI_NOTE_ENDPOINT=") && !env.contains("HGL_AI_RELAY"));
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(!prompt.contains("hgl-ai test log") && !prompt.contains("hgl-ai build log"));
}

/// The prompt of a worker's turn with a relay.
fn prompt_of(f: &Fixture) -> String {
    let r = f.while_held(&assign(), |_| {});
    assert_eq!(r["outcome"], "clean", "{r}");
    fs::read_to_string(f.root.join("prompt")).unwrap()
}

/// hgl-ai#7236: a conflict of two units ends `help` with 1, and its list still counts.
#[test]
fn a_prompt_names_only_the_groups_that_the_installed_program_lists() {
    let f = Fixture::implementor();
    let help = json!({"groups":[{"group":"build","unit":"builder"}],
        "conflicts":[{"group":"test","units":["a","b"]}]});
    fs::write(f.root.join("help-answer"), help.to_string()).unwrap();
    let prompt = prompt_of(&f);
    assert!(prompt.contains("hgl-ai build log BUILD"), "{prompt}");
    assert!(!prompt.contains("hgl-ai test log") && !prompt.contains("hgl-ai issues find"));
    assert!(
        prompt.contains("installed here: `hgl-ai test`, `hgl-ai issues`."),
        "{prompt}"
    );
}

#[test]
fn a_prompt_names_no_group_that_is_listed_without_its_program() {
    let f = Fixture::implementor();
    fs::write(f.root.join("no-test"), "").unwrap();
    let prompt = prompt_of(&f);
    assert!(prompt.contains("hgl-ai build log") && prompt.contains("hgl-ai issues find"));
    assert!(!prompt.contains("hgl-ai test log"), "{prompt}");
    assert!(
        prompt.contains("installed here: `hgl-ai test`."),
        "{prompt}"
    );
}

#[test]
fn a_list_that_fails_holds_up_no_turn() {
    let f = Fixture::implementor();
    let failed = json!({"groups":[],"message":"cannot read installed units: bad unit.toml"});
    fs::write(f.root.join("help-answer"), failed.to_string()).unwrap();
    let prompt = prompt_of(&f);
    assert!(prompt.contains("could not be read (cannot read installed units: bad unit.toml)"));
    assert!(!prompt.contains("hgl-ai build log"), "{prompt}");
}

#[test]
fn a_worker_is_told_why_no_issue_came_and_sends_nothing_else() {
    let f = Fixture::implementor();
    let r = f.while_held(&assign(), |held| {
        // Refused here, so the bridge next takes the issue below.
        let list = json!({"list":{"prefix":"doc.state.task."}});
        for (asked, what) in [
            (read_doc(), "may not read"),
            (list, "may not list"),
            (send("req.tester.run"), "may not send req.tester.run"),
            (send("req.rules.set"), "may not send req.rules.set"),
            (send("evt.roles.done"), "may not send evt.roles.done"),
        ] {
            let why = error(held.ask(asked));
            assert!(
                why.contains(&format!("the role implementor {what}")),
                "{why}"
            );
        }

        let whole = "issue #13 was made without unit:builder: the forge token may not set labels";
        let quoted =
            "the key names another write, or another sender's: \"a new write\" takes a new key";
        let bridge = "a worker may propose an issue only in the repository of its task: demo";
        for (reply, why) in [
            (
                json!({"ok":{"id":"req-1","state":"refused","reason":whole}}),
                whole,
            ),
            (
                json!({"ok":{"id":"req-1","state":"refused","reason":quoted}}),
                quoted,
            ),
            (json!({ "error": bridge }), bridge),
        ] {
            let command = held.issue(&PROPOSED);
            held.taken().answer(&reply.to_string());
            assert_eq!(ended(command, &PROPOSED), (1, json!({ "error": why })));
        }

        let command = held.issue(&PROPOSED);
        let unknown = json!({"error":"no answer in time","unknown":"req-0110-7c1e"});
        held.taken().answer(&unknown.to_string());
        let (exit, result) = ended(command, &PROPOSED);
        assert_eq!((exit, &result["id"]), (10, &json!("req-0110-7c1e")));

        // The bridge closes without a line.
        let command = held.issue(&PROPOSED);
        drop(held.taken());
        let (exit, result) = ended(command, &PROPOSED);
        let why = result["error"].as_str().unwrap();
        assert!(
            exit == 10 && why.contains("Run the same command again"),
            "{why}"
        );
    });
    assert_eq!(r["outcome"], "clean", "{r}");
}

#[test]
fn a_control_seat_finds_issues_and_proposes_none() {
    let f = Fixture::architect();
    let r = f.while_held(&f.signoff(), |held| {
        let found = held.ask(send("req.forge.find"));
        let taken = held.taken();
        assert_eq!(taken.1["send"]["kind"], "req.forge.find");
        let reply = r#"{"ok":{"id":"req-1","state":"done","value":{"issues":[]}}}"#;
        taken.answer(reply);
        assert_eq!(answer(found), format!("{reply}\n"));

        let why = error(held.ask(send("req.forge.write")));
        assert_eq!(why, "the role architect may not send req.forge.write");
        let (exit, result) = ended(held.issue(&PROPOSED), &PROPOSED);
        let why = result["error"].as_str().unwrap();
        assert!(exit == 1 && why.contains("needs a worker's turn"), "{why}");
    });
    assert_eq!(r["outcome"], "clean", "{r}");
}
