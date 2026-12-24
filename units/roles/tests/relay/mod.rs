//! hgl-ai#3671: a control seat's run reaches its bridge through the turn's endpoint. The
//! test plays the bridge, and the command that the run would type.
use super::prepared::{ARGS, TOKEN, accept, serve};
use super::*;
use std::{
    io::Read as _,
    net::{Shutdown, TcpListener, TcpStream},
    os::fd::OwnedFd,
    thread,
};

const DOC: &str = "doc.state.task.demo.12";

/// The run of a control seat's turn, held at its start until the test lets it go on.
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
    /// The next request that reaches the bridge, with the bridge's own token.
    pub fn taken(&self) -> Taken {
        let (stream, _) = self.bridge.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["token"], TOKEN);
        Taken(stream, request)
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

impl Fixture {
    /// Run the control seat's bound turn `req`, and `test` while its run waits.
    pub fn while_held(&self, req: &Value, test: impl FnOnce(Held)) -> Value {
        self.held(req, &ARGS, test)
    }

    /// The same with the arguments `args`. Only a bound turn prepares.
    pub fn held(&self, req: &Value, args: &[&str], test: impl FnOnce(Held)) -> Value {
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
        if args == ARGS {
            assert!(serve(&bridge, accept).is_some());
        }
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
