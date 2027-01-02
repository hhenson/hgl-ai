//! hgl-ai#2965: the bridge played at its private endpoint. Nothing of a turn happens
//! before its `accepted`, and no answer in between loses whose work is whose.
use super::*;
use std::{
    io::Read as _,
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::process::ExitStatusExt as _,
    process::{Child, ChildStdin, Output},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::Duration,
};

pub const TOKEN: &str = "0123456789abcdef";
pub const ARGS: [&str; 4] = ["--request", "request", "--json", "--prepared-v1"];
const FIRST: &str = "20261219T100000Z-host-a-impl-demo-12-1-1";
const SECOND: &str = "20261219T110000Z-host-a-impl-demo-12-1-2";
const THIRD: &str = "20261219T120000Z-host-a-impl-demo-12-1-3";

/// A child that one thread waits for and another can kill. It is reaped under the lock
/// alone, so a kill reaches it or nobody.
#[derive(Clone, Default)]
pub struct Shared(Arc<Mutex<Option<Child>>>);

impl Shared {
    /// Nothing where there is no child, or where it is reaped.
    fn kill(&self) -> std::io::Result<()> {
        self.0.lock().unwrap().as_mut().map_or(Ok(()), Child::kill)
    }

    fn set(&self, child: Child) {
        *self.0.lock().unwrap() = Some(child);
    }

    /// As [`Child::wait_with_output`], with the lock free until the child has ended.
    fn output(&self) -> Output {
        let (pid, mut out, mut err) = {
            let mut held = self.0.lock().unwrap();
            let child = held.as_mut().unwrap();
            let (out, err) = (child.stdout.take(), child.stderr.take());
            (child.id(), out.unwrap(), err.unwrap())
        };
        let stderr = thread::spawn(move || {
            let mut text = Vec::new();
            err.read_to_end(&mut text).unwrap();
            text
        });
        let mut stdout = Vec::new();
        out.read_to_end(&mut stdout).unwrap();
        let stderr = stderr.join().unwrap();
        loop {
            // SAFETY: waitid(2) writes only `info`, for which zeros are valid. With WNOWAIT
            // the child stays unreaped, and its id its own.
            let seen = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT)
            };
            if seen == 0 {
                break;
            }
            // A signal can interrupt it, as `Child::wait` allows for too.
            let e = std::io::Error::last_os_error();
            assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "waitid: {e}");
        }
        let status = self.0.lock().unwrap().as_mut().unwrap().wait().unwrap();
        Output {
            status,
            stdout,
            stderr,
        }
    }
}

/// Wakes the listener at this address when it goes, also by a panic, so that nobody waits
/// there for a role that nobody watches.
pub struct Wake(pub SocketAddr);

impl Drop for Wake {
    fn drop(&mut self) {
        // Refused where the listener is gone, and then nobody waits.
        let _ = TcpStream::connect(self.0);
    }
}

/// Says that the role has ended, and then wakes the listener, also by a panic.
struct Over {
    said: Arc<AtomicBool>,
    _wake: Wake,
}

impl Drop for Over {
    fn drop(&mut self) {
        self.said.store(true, Ordering::SeqCst);
    }
}

/// The role that waits for its reply.
pub struct Asking {
    role: Shared,
    stdin: ChildStdin,
}

impl Asking {
    pub fn kill(&self) {
        self.role.kill().unwrap();
    }

    /// Its process, which the files that it writes are named by.
    pub fn id(&self) -> u32 {
        self.role.0.lock().unwrap().as_ref().unwrap().id()
    }
}

/// End the turn `req`. More than a pipe holds: the write ends once the role has read the end.
fn end_is_read(stdin: &mut ChildStdin, req: &Value) {
    let end = json!({"turn":req["turn_id"],"decision":{"action":"end"},"reason":"stuck"});
    let lines = format!("{end}\n{}", "\n".repeat(1 << 20));
    stdin.write_all(lines.as_bytes()).unwrap();
}

pub fn accept(p: &Value) -> Option<String> {
    let mut yes = p.clone();
    yes.as_object_mut().unwrap().remove("checkpoint");
    yes["start"] = json!("evt-start");
    yes["repeat"] = json!(false);
    Some(json!({ "accepted": yes }).to_string())
}

pub fn refuse(p: &Value) -> Option<String> {
    let no = json!({"turn_id":p["turn_id"],"binding":p["binding"],"code":"displaced",
        "reason":"binding 8 took over","recorded":false});
    Some(json!({ "refused": no }).to_string())
}

/// Answer the next request but a read of the rules; none where the role has ended. The rules
/// here place no layer.
pub fn serve(
    listener: &TcpListener,
    reply: impl FnOnce(&Value) -> Option<String>,
) -> Option<Value> {
    serve_until(listener, None, || true, reply)
}

/// The same for a connection that closes with no request: only where `ended` says so has the
/// role ended. It can also be the [`Wake`] of another test, whose listener is gone and whose
/// port this listener got (hgl-ai#6134). `records` has the builder's and the tester's records
/// by their names.
fn serve_until(
    listener: &TcpListener,
    records: Option<&Path>,
    ended: impl Fn() -> bool,
    reply: impl FnOnce(&Value) -> Option<String>,
) -> Option<Value> {
    let (mut stream, request) = loop {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        if line.is_empty() {
            if ended() {
                return None;
            }
            continue;
        }
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["token"], TOKEN);
        let answer = match request["read"]["doc"].as_str() {
            Some("doc.rules") => json!({"ok":{"revision":7,"value":{"context":{}}}}),
            Some(name)
                if name.starts_with("doc.builder.build.")
                    || name.starts_with("doc.tester.run.")
                    || name.starts_with("doc.forge.branch.") =>
            {
                match records
                    .map(|dir| dir.join(name))
                    .filter(|file| file.exists())
                {
                    Some(file) => json!({"ok":{"revision":7,"value":read(file)}}),
                    None => json!({"ok":{"missing":true}}),
                }
            }
            _ => break (stream, request),
        };
        writeln!(stream, "{answer}").unwrap();
    };
    let mut record = json!({"request":request,"reply":{"error":"none"}});
    let errors = check("cmd.bridge.prepared.v1", &record);
    assert!(errors.is_empty(), "{errors:?} {record}");
    let prepared = record["request"]["prepared"].take();
    if let Some(line) = reply(&prepared) {
        writeln!(stream, "{line}").unwrap();
    }
    Some(prepared)
}

impl Fixture {
    pub fn bound_command(&self, req: &Value, listener: &TcpListener) -> Command {
        self.bridged(req, listener, &ARGS)
    }

    /// The turn as a bridge at `listener` starts it, with the arguments `args`.
    pub fn bridged(&self, req: &Value, listener: &TcpListener, args: &[&str]) -> Command {
        let from = self.command(req);
        let mut cmd = Command::new(self.role());
        for (key, value) in from.get_envs() {
            if let Some(value) = value {
                cmd.env(key, value);
            }
        }
        cmd.arg("turn")
            .args(args)
            .current_dir(&self.root)
            .env(
                "HGL_AI_NOTE_ENDPOINT",
                listener.local_addr().unwrap().to_string(),
            )
            .env("HGL_AI_NOTE_TOKEN", TOKEN);
        cmd
    }

    /// Run a turn that the bridge started. `reply` stands for the bridge while the role
    /// waits. Returns the output and what the role asked, if it did.
    pub fn asked(
        &self,
        req: &Value,
        reply: impl FnOnce(&Value, &mut Asking) -> Option<String>,
    ) -> (std::process::Output, Option<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut role: Child = self
            .bound_command(req, &listener)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut asking = Asking {
            role: self.asking.clone(),
            stdin: role.stdin.take().unwrap(),
        };
        // Before the reply, which can kill it.
        self.asking.set(role);
        let role = self.asking.clone();
        // Its end wakes the listener, whether it asked or not.
        let ended = Arc::new(AtomicBool::new(false));
        let over = Over {
            said: ended.clone(),
            _wake: Wake(address),
        };
        let done = thread::spawn(move || {
            let _over = over;
            role.output()
        });
        let ended = || ended.load(Ordering::SeqCst);
        let records = self.root.join("records");
        let records = Some(records.as_path());
        let prepared = serve_until(&listener, records, ended, |p| reply(p, &mut asking));
        if prepared.is_some() {
            let again = serve_until(&listener, records, ended, |p| {
                panic!("a second request: {p}")
            });
            assert_eq!(again, None);
        }
        (done.join().unwrap(), prepared)
    }

    pub fn bound(
        &self,
        req: &Value,
        reply: impl FnOnce(&Value) -> Option<String>,
    ) -> (Value, Option<Value>) {
        let (output, prepared) = self.asked(req, |p, _| reply(p));
        (self.checked(req, &ARGS, output), prepared)
    }

    /// Run `req` and end it while it waits for a read of the bridge. `meet` plays the bridge
    /// up to that read, which is then answered with `reply`. Returns the bridge too.
    pub fn ended_in_a_read(
        &self,
        req: &Value,
        args: &[&str],
        meet: impl FnOnce(&TcpListener) -> super::relay::Taken,
        reply: &Value,
    ) -> (Value, TcpListener) {
        let bridge = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut role = self
            .bridged(req, &bridge, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let taken = meet(&bridge);
        let mut stdin = role.stdin.take().unwrap();
        end_is_read(&mut stdin, req);
        taken.answer(&reply.to_string());
        let r = self.checked(req, args, role.wait_with_output().unwrap());
        assert_eq!(r["outcome"], "failed", "{r}");
        assert_eq!(r["failure"]["ending"]["kind"], "controller-ended", "{r}");
        (r, bridge)
    }

    fn accepted(&self, req: &Value) -> (Value, Value) {
        let (r, p) = self.bound(req, accept);
        (r, p.expect("a request"))
    }

    fn journal(&self) -> Value {
        read(self.src.parent().unwrap().join("work.json"))
    }

    fn keep(&self, journal: &Value) {
        let path = self.src.parent().unwrap().join("work.json");
        fs::write(path, journal.to_string()).unwrap();
    }

    fn git(&self, args: &[&str]) -> String {
        self.git.run(&self.src, args).unwrap().trim_end().to_owned()
    }

    /// The forge takes nothing until [`Fixture::open`].
    pub fn shut(&self) {
        script(&self.forge.join("hooks/pre-receive"), "exit 1");
    }
    pub fn open(&self) {
        fs::remove_file(self.forge.join("hooks/pre-receive")).unwrap();
    }

    /// Nothing ran, and the turn says nothing of its own.
    fn held_back(&self, r: &Value, runs: usize) {
        assert_eq!(r["outcome"], "prep-failed", "{r}");
        assert_eq!(r["messages"], json!([]));
        assert!(r.get("round_end").is_none() && r.get("run").is_none());
        assert_eq!(self.run.runs().len(), runs);
        assert_eq!(self.cap.runs().len(), runs);
    }
}

fn turn(id: &str, owed: Option<Value>) -> Value {
    let mut j = assign();
    j["turn_id"] = json!(id);
    if let Some(owed) = owed {
        j["owed"] = owed;
    }
    j
}

fn alone(mut req: Value) -> Value {
    req.as_object_mut().unwrap().remove("notes");
    req
}

#[test]
fn a_writer_states_its_start_before_it_does_anything() {
    let f = Fixture::new();
    f.adaptor("env >\"$HGL_AI_TASK_DIR/env\"\nexec run/program \"$@\"");
    for program in ["git", "hgl-ai"] {
        let path = f.root.join("bin").join(program);
        let real = if path.exists() {
            fs::rename(&path, path.with_extension("player")).unwrap();
            "\"$0.player\"".into()
        } else {
            format!("env PATH=\"${{PATH#*:}}\" {program}")
        };
        script(
            &path,
            &format!(
                "case \"${{HGL_AI_NOTE_TOKEN:-}}\" in {TOKEN}) touch '{}/leaked' ;; esac\nexec {real} \"$@\"",
                f.root.display()
            ),
        );
    }
    let mut j = turn(FIRST, None);
    for session in ["new", "resume"] {
        let start = f.head();
        let runs = f.run.runs().len();
        let (r, p) = f.bound(&j, |p| {
            assert_eq!(f.run.runs().len(), runs);
            assert_eq!(f.cap.runs().len(), runs);
            assert_eq!(f.location.runs().len(), runs);
            assert_eq!(
                (f.head(), f.git(&["status", "--porcelain"])),
                (start.clone(), "".into())
            );
            let journal = f.journal();
            assert_eq!(journal["successor"]["turn"], j["turn_id"]);
            assert!(journal.get("active").is_none());
            accept(p)
        });
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        assert_eq!(
            p.unwrap(),
            json!({"turn_id":j["turn_id"],"binding":1,"writes":true,"start_head":start,"session":session})
        );
        assert!(f.journal().get("successor").is_none());
        j["turn_id"] = json!(SECOND);
        j["binding"]["session"] = json!("continued");
    }
    assert!(!f.root.join("leaked").exists());
    let env = fs::read_to_string(f.src.parent().unwrap().join("env")).unwrap();
    assert!(env.contains("HGL_AI_NOTE_TOKEN=") && !env.contains(TOKEN));
    // Its relay is the role's own endpoint, and the turn has a name that no adaptor changes.
    let get = |key: &str| env.lines().find_map(|l| l.strip_prefix(key)).unwrap();
    assert_eq!(get("HGL_AI_RELAY="), get("HGL_AI_NOTE_ENDPOINT="));
    assert_eq!(get("HGL_AI_TURN_ID="), SECOND);
    assert_eq!(get("HGL_AI_TURN_REPO="), "demo");
}

#[test]
fn a_turn_without_a_yes_runs_nothing_and_only_a_refusal_forgets_it() {
    let f = Fixture::new();
    let (head, j) = (f.head(), turn(FIRST, None));
    let other = |key: &'static str, value: Value| {
        move |p: &Value| {
            let mut p = p.clone();
            p[key] = value.clone();
            accept(&p)
        }
    };
    let mixed = |p: &Value| {
        let mut both: Value = serde_json::from_str(&accept(p).unwrap()).unwrap();
        both["error"] = json!("no");
        Some(both.to_string())
    };
    type Reply<'a> = &'a dyn Fn(&Value) -> Option<String>;
    let broken = |p: &Value| {
        let mut no: Value = serde_json::from_str(&refuse(p).unwrap()).unwrap();
        no["refused"]["reason"] = json!("binding 8\ntook over");
        Some(no.to_string())
    };
    let cases: [(Reply, bool); 9] = [
        (&|_| None, true),
        (&other("turn_id", json!(SECOND)), true),
        (&other("binding", json!(2)), true),
        (&other("start_head", Value::Null), true),
        (&mixed, true),
        (&broken, true),
        (&|_| Some("{\"accepted\":".into()), true),
        (
            &|_| Some(json!({"error":"command unavailable"}).to_string()),
            true,
        ),
        (&refuse, false),
    ];
    for (i, (reply, kept)) in cases.into_iter().enumerate() {
        let (r, p) = f.bound(&j, reply);
        assert!(p.is_some());
        f.held_back(&r, 0);
        assert!(r.get("handoff").is_none() && r.get("owed_end").is_none());
        assert_eq!(f.journal().get("successor").is_some(), kept, "{i}: {r}");
        assert_eq!(f.free.runs().len(), i + 1);
        assert_eq!(f.head(), head);
    }
    // No debt came of any of them.
    f.pushed(&f.accepted(&turn(SECOND, None)).0);
}

#[test]
fn a_turn_that_must_prepare_and_cannot_has_no_effect() {
    let f = Fixture::new();
    let mut cmd = f.command(&turn(FIRST, None));
    cmd.arg("--prepared-v1");
    let output = cmd.output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(f.tree.runs().is_empty());
}

/// The answer is lost, or the role is, and the bridge kept the turn or did not.
#[test]
fn the_next_request_says_whose_debt_a_lost_answer_left() {
    for (kept, killed) in [(false, false), (false, true), (true, false), (true, true)] {
        let f = Fixture::new();
        f.shut();
        let start = f.head();
        let (first, _) = f.accepted(&turn(FIRST, None));
        assert_eq!(first["round_end"]["pushed"], false, "{first}");
        let h1 = f.head();
        assert_ne!(h1, start);
        let owed = json!({"turn":"evt-first","refusal":"declined","committed":h1});
        let (output, p) = f.asked(&turn(SECOND, Some(owed.clone())), |_, role| {
            if killed {
                role.kill();
            }
            None
        });
        let p = p.unwrap();
        assert_eq!(p["start_head"], h1);
        let cp = &p["checkpoint"];
        assert_eq!(
            (&cp["turn"], &cp["head"], &cp["committed"], &cp["pushed"]),
            (&json!("evt-first"), &json!(h1), &json!(h1), &json!(false))
        );
        assert_eq!(cp["commits"], json!([h1]));
        let role = &cp["handoff"]["role"];
        assert_eq!(
            (&role["turn"], &role["owed"]),
            (&json!(FIRST), &json!(true))
        );
        assert_ne!(role["head"], json!(h1));
        if killed {
            assert!(!output.status.success());
        } else {
            let req = turn(SECOND, Some(owed.clone()));
            let r = f.checked(&req, &ARGS, output);
            f.held_back(&r, 1);
            assert_eq!(r["owed_end"]["committed"], h1);
            assert_eq!(r["owed_end"]["pushed"], false);
            assert_eq!(r["handoff"]["role"]["owed"], true);
        }
        assert_eq!(f.head(), h1);

        // What the tree holds past the commit is no part of the old round end.
        fs::write(f.src.join("left"), "over").unwrap();
        f.open();
        let mut owed = owed;
        if kept {
            owed["turn"] = json!("evt-second");
        }
        let (r, p) = f.accepted(&turn(THIRD, Some(owed)));
        f.pushed(&r);
        let cp = &p["checkpoint"];
        let (end, writer, commits) = if kept {
            ("evt-second", SECOND, json!([]))
        } else {
            ("evt-first", FIRST, json!([h1]))
        };
        assert_eq!(
            (&cp["turn"], &cp["pushed"]),
            (&json!(end), &json!(true)),
            "{p}"
        );
        assert_eq!(cp["handoff"]["role"]["turn"], writer);
        assert_eq!(cp["commits"], commits);
        assert_eq!(
            (&cp["committed"], &p["start_head"]),
            (&json!(h1), &json!(h1))
        );
        assert_eq!(f.git(&["rev-parse", "HEAD^"]), h1);
        assert_eq!(f.git(&["show", "HEAD:left"]), "over");
    }
}

/// Killed after the bridge said yes: its run edited the tree, and no head is known.
#[test]
fn an_accepted_writer_that_died_gets_its_work_and_the_next_its_own() {
    for solo in [true, false] {
        let f = Fixture::new();
        f.groups();
        let start = f.head();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cmd = f.bound_command(&turn(FIRST, None), &listener);
        thread::scope(|s| {
            s.spawn(|| serve_until(&listener, None, || false, accept));
            f.orphaned(cmd);
        });
        assert_eq!(f.journal()["active"], json!([FIRST, start]));
        let mut req = turn(SECOND, Some(json!({"turn":"evt-first"})));
        req["binding"]["model"] = json!("replacement");
        if solo {
            // A round end alone prepares nothing.
            let (r, p) = f.bound(&alone(req), |p| panic!("{p}"));
            assert_eq!(p, None);
            assert_eq!(r["outcome"], "clean", "{r}");
            assert_eq!(r["owed_end"]["committed"], f.head());
            continue;
        }
        let (r, p) = f.accepted(&req);
        f.pushed(&r);
        let h2 = f.git(&["rev-parse", "HEAD^"]);
        let cp = &p["checkpoint"];
        assert_eq!(
            (&p["start_head"], &cp["committed"]),
            (&json!(h2), &json!(h2))
        );
        assert_eq!(
            (&cp["commits"], &cp["pushed"]),
            (&json!([h2]), &json!(true))
        );
        let role = &cp["handoff"]["role"];
        assert_eq!((&role["turn"], &role["head"]), (&json!(FIRST), &json!(h2)));
        assert!(
            !f.git(&["log", "-1", "--format=%B", &h2])
                .contains("replacement")
        );
        assert_eq!(r["owed_end"]["committed"], h2);
    }
}

/// A restart cut the first turn short, so nobody has the refusal, and this one may send no
/// message: the bridge drops what a turn says that prepared nothing (hgl-ai#4260).
#[test]
fn a_hygiene_refusal_that_only_a_round_end_meets_is_the_reason_of_its_failure() {
    let f = Fixture::new();
    // Built when it runs, so that this source holds no such path.
    let path = ["/", "home/someone/x"].concat();
    f.adaptor(&format!(
        "printf 'one\\n{path}\\n' >\"$9/report.rs\"\nexec run/program \"$@\""
    ));
    let (first, _) = f.accepted(&turn(FIRST, None));
    let mut owed = json!({"turn":"evt-first"});
    let (r, p) = f.bound(&alone(turn(SECOND, Some(owed.clone()))), |p| panic!("{p}"));
    assert_eq!(p, None);
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["messages"], json!([]));
    let why = r["failure"]["why"].as_str().unwrap();
    assert!(why.contains("home-path at report.rs:2"), "{why}");
    assert!(!r.to_string().contains(&path), "{r}");
    assert_eq!(r["owed_end"]["pushed"], false);
    // The turn that owes it has said it.
    owed["refusal"] = first["round_end"]["refusal"].clone();
    let (r, _) = f.bound(&alone(turn(THIRD, Some(owed))), |p| panic!("{p}"));
    assert_eq!(
        (&r["outcome"], &r["messages"]),
        (&json!("blocked"), &json!([]))
    );
}

/// Longer than any wait on a loaded host, and shorter than the silence that ends the whole
/// test program without a word of where it stood.
const HANG: Duration = Duration::from_secs(120);

/// For a stopped wait to reap its process.
const REAP: Duration = Duration::from_secs(30);

/// What `wait` gives. One that never ends fails the test by its name, `what`.
fn within<T: Send + 'static>(what: &str, wait: impl FnOnce() -> T + Send + 'static) -> T {
    within_or(what, || {}, wait)
}

/// The same, where `stop` ends the process that a hanging `wait` waits for.
fn within_or<T: Send + 'static>(
    what: &str,
    stop: impl FnOnce(),
    wait: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (done, ended) = mpsc::channel();
    let waiting = thread::spawn(move || {
        let _ = done.send(wait());
    });
    // test-sleeps: exception: a hang guard around an event wait, to name the one that hangs
    match ended.recv_timeout(HANG) {
        Ok(got) => got,
        Err(RecvTimeoutError::Timeout) => {
            stop();
            // test-sleeps: exception: a hang guard around the end of the stopped wait
            let _ = ended.recv_timeout(REAP);
            panic!("still waiting after {HANG:?}: {what}")
        }
        // It panicked: its own words are the failure.
        Err(RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(waiting.join().unwrap_err())
        }
    }
}

/// The first role, until [`First::end`].
struct First {
    role: Option<Child>,
    hold: fs::File,
}

impl First {
    /// Kill it while it waits for its `tree free`, and then let that go on.
    fn end(mut self) {
        let role = self.role.as_mut().unwrap();
        role.kill().unwrap();
        let status = role.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{status}");
        self.hold.write_all(b"go\n").unwrap();
        self.role = None;
    }
}

/// A failed test leaves neither the role nor its `tree free`, as far as it can. It waits for
/// neither: that could keep back the failure.
impl Drop for First {
    fn drop(&mut self) {
        if let Some(mut role) = self.role.take() {
            let _ = role.kill();
            let _ = self.hold.write_all(b"go\n");
            let _ = thread::Builder::new().spawn(move || role.wait());
        }
    }
}

/// Killed after its push, before its result: only the journal has its turn id.
#[test]
fn a_writer_that_died_after_its_push_is_still_named() {
    let f = within("the fixture is made", || {
        let f = Fixture::new();
        for name in ["hold", "started"] {
            f.fifo(name);
        }
        f
    });
    fs::write(f.root.join("hold-on"), "free").unwrap();
    // Open for both, so that neither end of a pipe waits for the other to open.
    let open = |name: &str| {
        let mut both = fs::File::options();
        both.read(true).write(true);
        both.open(f.root.join(name)).unwrap()
    };
    let (hold, both) = (open("hold"), open("started"));
    let mut started = BufReader::new(fs::File::open(f.root.join("started")).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // As another test's late `Wake` does.
    drop(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
    let mut cmd = f.bound_command(&turn(FIRST, None), &listener);
    let first = First {
        hold: hold.try_clone().unwrap(),
        role: Some(
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        ),
    };
    // Nothing wakes this listener, so what closes with no request is not the role.
    within("the first role asks the bridge", move || {
        serve_until(&listener, None, || false, accept).unwrap()
    });
    let mut started = within("the first role starts `tree free`", move || {
        let mut line = String::new();
        started.read_line(&mut line).unwrap();
        assert_eq!(line, "held\n");
        started
    });
    within("the killed role ends", move || first.end());
    // The orphaned `tree free` ends before the next turn. From here on it alone has
    // `started` open for writing; `hold` stays open here, so that its line is not lost.
    drop(both);
    within("the orphaned `tree free` ends", move || {
        let mut rest = String::new();
        started.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "");
    });
    drop(hold);
    let (f, head) = within("Git reads the head", move || {
        let head = f.head();
        (f, head)
    });
    let asking = f.asking.clone();
    let stop = || {
        let _ = asking.kill();
    };
    let (f, r, p) = within_or("the second turn ends", stop, move || {
        let (r, p) = f.accepted(&turn(SECOND, Some(json!({"turn":"evt-first"}))));
        (f, r, p)
    });
    within("Git shows the second turn's push", move || f.pushed(&r));
    let cp = &p["checkpoint"];
    assert_eq!(
        (&cp["committed"], &cp["pushed"]),
        (&json!(head), &json!(true))
    );
    assert_eq!(cp["commits"], json!([head]));
    assert_eq!(cp["handoff"]["role"]["turn"], FIRST);
}

/// hgl-ai#2976: the push went through, and the journal has lost its writer or has the end's
/// id for it. The bridge's word is the writer, alone and with a successor.
#[test]
fn the_writer_that_the_bridge_names_replaces_a_lost_one_and_the_ends_id() {
    let owed = json!({"turn":"evt-first","writer":FIRST});
    for fallback in [false, true] {
        for solo in [false, true] {
            let f = Fixture::new();
            let start = f.head();
            f.pushed(&f.accepted(&turn(FIRST, None)).0);
            let head = f.head();
            let mut journal = f.journal();
            journal.as_object_mut().unwrap().remove("wrote");
            if fallback {
                journal["active"] = json!(["evt-first", start]);
                journal["checkpoint"] = json!({"end":"evt-first","writer":"evt-first",
                    "start":start,"committed":head});
            }
            f.keep(&journal);
            let mut req = turn(SECOND, Some(owed.clone()));
            if solo {
                let (r, p) = f.bound(&alone(req.clone()), |p| panic!("{p}"));
                assert_eq!(p, None);
                assert_eq!(r["outcome"], "clean", "{r}");
                assert_eq!(r["owed_end"]["turn"], "evt-first");
                assert_eq!(r["owed_end"]["pushed"], true);
                assert_eq!(r["record"]["from_turn"], "evt-first");
                assert_eq!(f.run.runs().len(), 1);
            } else {
                let (r, p) = f.accepted(&req);
                f.pushed(&r);
                let cp = &p["checkpoint"];
                assert_eq!(
                    (&cp["turn"], &cp["head"]),
                    (&json!("evt-first"), &json!(head))
                );
                assert_eq!(cp["handoff"]["role"]["turn"], FIRST);
                assert_eq!(r["owed_end"]["turn"], "evt-first");
                assert_eq!(r["record"]["from_turn"], "evt-first");
            }
            assert_eq!(f.journal()["checkpoint"]["writer"], FIRST);
            let make = &f.tree.runs()[1]["request"];
            assert_eq!(make["recover"], json!({"turn":FIRST}));
            assert_eq!(make["user"]["turn"], SECOND);

            // An older bridge names nobody: the debt is paid, and nobody is prepared.
            if fallback && !solo {
                f.keep(&journal);
                f.git(&["reset", "-q", "--hard", &head]);
                req["owed"] = json!({"turn":"evt-first"});
                let (r, p) = f.bound(&req, |p| panic!("{p}"));
                assert_eq!(p, None);
                assert_eq!(r["outcome"], "failed", "{r}");
                assert_eq!(r["owed_end"]["pushed"], true);
                names(&r, "does not name the turn", &["is paid"]);
                let runs = f.tree.runs();
                assert!(runs.last().unwrap()["request"].get("recover").is_none());
            }
        }
    }
}

#[test]
fn a_journal_that_names_another_writer_prepares_and_changes_nothing() {
    let f = Fixture::new();
    f.shut();
    f.accepted(&turn(FIRST, None));
    f.open();
    fs::write(f.src.join("left"), "over").unwrap();
    let (head, journal) = (f.head(), f.journal());
    assert_eq!(journal["active"][0], FIRST);
    let owed = json!({"turn":"evt-other","writer":THIRD});
    let req = turn(SECOND, Some(owed));
    for req in [req.clone(), alone(req)] {
        let (r, p) = f.bound(&req, |p| panic!("{p}"));
        assert_eq!(p, None);
        f.held_back(&r, 1);
        assert!(r.get("owed_end").is_none(), "{r}");
        names(&r, "as the writer of the owed round end", &["tree remove"]);
        assert_eq!((f.head(), f.journal()), (head.clone(), journal.clone()));
        assert_eq!(fs::read_to_string(f.src.join("left")).unwrap(), "over");
    }
}

/// hgl-ai#2990: tree gives the dead writer's checkout as it is, and the repair is told why.
#[test]
fn a_diverged_branch_is_recovered_as_it_is_and_shown_to_the_repair() {
    let f = Fixture::new();
    f.shut();
    f.accepted(&turn(FIRST, None));
    f.open();
    let h1 = f.head();
    // Another commit on the pushed branch.
    let tree = f.git(&["rev-parse", "HEAD^^{tree}"]);
    let theirs = f.git(&["commit-tree", &tree, "-p", "HEAD^", "-m", "theirs"]);
    f.git(&[
        "push",
        "-q",
        "origin",
        &format!("{theirs}:refs/heads/q12-fix"),
    ]);
    f.tree.answer("recover-refresh-blocked.json").unwrap();
    let owed = json!({"turn":"evt-first","writer":FIRST,"committed":h1});

    let (r, p) = f.bound(&alone(turn(SECOND, Some(owed.clone()))), |p| panic!("{p}"));
    assert_eq!(p, None);
    assert_eq!(r["owed_end"]["pushed"], false, "{r}");
    assert_eq!((f.head(), f.run.runs().len()), (h1.clone(), 1));

    let (r, p) = f.accepted(&turn(THIRD, Some(owed)));
    let cp = &p["checkpoint"];
    assert_eq!(
        (&cp["committed"], &cp["pushed"]),
        (&json!(h1), &json!(false))
    );
    assert_eq!(cp["handoff"]["role"]["turn"], FIRST);
    assert_eq!(p["start_head"], h1);
    assert_eq!(r["round_end"]["pushed"], false, "{r}");
    assert_eq!(f.git(&["show", &format!("{h1}:file")]), "change");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    for part in [
        "branch q12-fix has diverged from origin/q12-fix",
        "Files in the way: src/lib.rs",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    assert_eq!(
        f.git(&["ls-remote", "origin", "refs/heads/q12-fix"])[..40],
        theirs
    );
}

#[test]
fn an_unrelated_claim_on_the_tree_stops_the_recovery() {
    let f = Fixture::new();
    f.shut();
    f.accepted(&turn(FIRST, None));
    f.open();
    let (head, journal, freed) = (f.head(), f.journal(), f.free.runs().len());
    f.tree.answer("recover-in-use.json").unwrap();
    let owed = json!({"turn":"evt-first","writer":FIRST,"committed":head});
    let (r, p) = f.bound(&turn(SECOND, Some(owed)), |p| panic!("{p}"));
    assert_eq!(p, None);
    assert_eq!(r["outcome"], "busy", "{r}");
    assert_eq!((f.head(), f.journal()), (head, journal));
    assert_eq!((f.run.runs().len(), f.free.runs().len()), (1, freed));
}

#[test]
fn a_repair_starts_at_the_first_recovery_commit_and_one_push_covers_both() {
    let f = Fixture::new();
    f.shut();
    f.adaptor("touch \"$9/reject.rej\"\nexec run/program \"$@\"");
    let (first, _) = f.accepted(&turn(FIRST, None));
    assert!(first["record"].get("end_head").is_none(), "{first}");
    let refusal = first["round_end"]["refusal"].clone();
    let owed = json!({"turn":"evt-first","refusal":refusal});
    // The answer is lost, so the recovery has its commit and the repair is still to run.
    let (r, p) = f.bound(&turn(SECOND, Some(owed.clone())), |_| None);
    f.held_back(&r, 1);
    let h2 = f.head();
    let cp = &p.unwrap()["checkpoint"];
    assert_eq!(
        (&cp["committed"], &cp["pushed"]),
        (&json!(h2), &json!(false))
    );
    assert!(cp["refusal"].as_str().unwrap().contains("hygiene"), "{cp}");
    assert!(f.src.join("reject.rej").exists());

    // The bridge kept nothing of it, and does not know the commit. The forge opens only
    // for the repair.
    script(&f.forge.join("hooks/pre-receive"), "test -f allow");
    f.adaptor("touch forge.git/allow\nrm \"$9/reject.rej\"\nexec run/program \"$@\"");
    let (r, p) = f.accepted(&turn(THIRD, Some(owed)));
    f.pushed(&r);
    assert_eq!(
        (&p["start_head"], &p["checkpoint"]["pushed"]),
        (&json!(h2), &json!(false))
    );
    assert_eq!(p["checkpoint"]["handoff"]["role"]["turn"], FIRST);
    assert_eq!(f.git(&["rev-parse", "HEAD^"]), h2);
    assert_eq!(r["round_end"]["commits"], json!([f.head()]));
    let paid = &r["owed_end"];
    assert_eq!(
        (&paid["committed"], &paid["pushed"]),
        (&json!(h2), &json!(true))
    );
    assert!(paid.get("refusal").is_none());
}

#[test]
fn an_unchanged_head_that_the_forge_lacks_is_a_checkpoint_of_no_commit() {
    let f = Fixture::new();
    f.shut();
    f.adaptor("rm \"$9/file\"\nexec run/program \"$@\"");
    let start = f.head();
    let (first, _) = f.accepted(&turn(FIRST, None));
    assert_eq!(first["round_end"]["pushed"], false, "{first}");
    assert_eq!(f.head(), start);
    let owed = json!({"turn":"evt-first","committed":start});
    f.open();
    let (r, p) = f.accepted(&turn(SECOND, Some(owed)));
    let cp = &p["checkpoint"];
    assert_eq!(
        (&cp["committed"], &cp["commits"]),
        (&json!(start), &json!([]))
    );
    assert_eq!(
        (&p["start_head"], &cp["pushed"]),
        (&json!(start), &json!(true))
    );
    assert_eq!(r["round_end"]["pushed"], true);
}

#[test]
fn a_checkout_that_left_the_known_commit_stays_owed_and_starts_nobody() {
    let f = Fixture::new();
    f.shut();
    f.accepted(&turn(FIRST, None));
    let h1 = f.head();
    f.open();
    f.git(&["commit", "-q", "--allow-empty", "-m", "drift"]);
    let owed = json!({"turn":"evt-first","committed":h1});
    let (r, p) = f.bound(&turn(SECOND, Some(owed)), |p| panic!("{p}"));
    assert_eq!(p, None);
    assert_eq!(r["outcome"], "failed", "{r}");
    let end = &r["owed_end"];
    assert_eq!(
        (&end["committed"], &end["pushed"]),
        (&json!(h1), &json!(false))
    );
    assert!(end["refusal"].as_str().unwrap().contains(&h1), "{end}");
    assert_eq!(f.run.runs().len(), 1);
    assert!(
        f.git
            .run(&f.forge, ["rev-parse", "--verify", "q12-fix"])
            .is_err()
    );
}

/// An end while the role waits: the bridge's answer still decides whether there is a
/// round end to make.
#[test]
fn an_end_during_the_exchange_waits_for_the_answer_and_launches_nothing() {
    for yes in [true, false] {
        let f = Fixture::new();
        let req = turn(FIRST, None);
        let (output, _) = f.asked(&req, |p, role| {
            end_is_read(&mut role.stdin, &req);
            accept(p).filter(|_| yes)
        });
        let r = f.checked(&req, &ARGS, output);
        assert_eq!(r["failure"]["ending"]["kind"], "controller-ended", "{r}");
        assert!(f.cap.runs().is_empty() && f.run.runs().is_empty());
        assert_eq!(r["messages"], json!([]));
        assert_eq!(r.get("round_end").is_some(), yes);
        let journal = f.journal();
        assert!(journal.get("active").is_none(), "{r} {journal}");
        assert_eq!(journal.get("successor").is_some(), !yes);
        if yes {
            f.pushed(&r);
        }
    }
}

#[test]
fn main_is_merged_only_after_the_yes() {
    let f = Fixture::new();
    let main = f.conflicting();
    f.model("echo settled >both; rm gone");
    let mut j = f.sent_back(&main);
    j["turn_id"] = json!(FIRST);
    let start = f.head();
    for yes in [false, true] {
        let (r, p) = f.bound(&j, |p| {
            assert!(f.rev("MERGE_HEAD").is_none());
            if yes { accept(p) } else { refuse(p) }
        });
        assert_eq!(p.unwrap()["start_head"], start);
        assert!(f.rev("MERGE_HEAD").is_none());
        if yes {
            f.pushed(&r);
            assert_eq!(f.rev("HEAD^2"), Some(main.clone()));
        } else {
            f.held_back(&r, 0);
        }
    }
}

#[test]
fn a_reviewer_reads_the_thread_and_history_only_in_a_new_session() {
    for role in ["review", "review-final"] {
        let f = Fixture::reviewer();
        let mut j = f.review(role, "clean");
        let session = format!("claude-opus-5-5-[{role}-demo#12]");
        j["binding"]["session"] = json!(session);
        j["history"] = json!([{"env":{"id":"note-old"},"body":{"text":"earlier words"}}]);
        let prompt = || fs::read_to_string(f.root.join("prompt")).unwrap();
        let (r, p) = f.bound(&j, |_| None);
        assert!(p.is_some());
        f.held_back(&r, 0);
        // The first round again starts a new session.
        let (r, p) = f.accepted(&j);
        assert!(find(&r, "evt.roles.receipt").is_some(), "{r}");
        assert_eq!(
            p,
            json!({"turn_id":j["turn_id"],"binding":1,"writes":false,"start_head":f.head(),"session":"new"})
        );
        assert!(prompt().contains("Task thread") && prompt().contains("earlier words"));
        let earlier = f.head();
        f.change("corrected");
        let (thread, history) = (j["thread"].clone(), j["history"].clone());
        j = f.review(role, "clean");
        j["turn_id"] = json!(format!("20261219T110000Z-host-a-{role}-demo-12-1-2"));
        j["binding"]["session"] = json!(session);
        j["thread"] = thread;
        j["history"] = history;
        let main = fs::read_to_string(f.root.join("task-main")).unwrap();
        j["notes"][0]["note"]["body"]["review"] = json!({"round":2,"earlier":earlier,
            "earlier_scope":[main,null],"findings":[]});
        let (r, p) = f.accepted(&j);
        assert!(find(&r, "evt.roles.receipt").is_some(), "{r}");
        assert_eq!(
            (&p["session"], &p["start_head"]),
            (&json!("resume"), &json!(f.head()))
        );
        assert!(!prompt().contains("Task thread") && !prompt().contains("earlier words"));
    }
}

#[test]
fn a_ready_pass_states_what_it_reads_and_the_debt_that_it_paid() {
    let f = Fixture::new();
    f.shut();
    f.accepted(&turn(FIRST, None));
    let h1 = f.head();
    f.open();
    let owed = json!({"turn":"evt-first","committed":h1});
    let handoff = json!({"role":{"turn":FIRST,"head":h1}});
    let build = json!({"id":"20261219-085000-4c2a19"});
    f.built_as(&build, json!({}));
    let mut j = f.ready_pass(&handoff, &build["id"]);
    j["owed"] = owed;
    let (r, _) = f.bound(&j, |_| None);
    f.held_back(&r, 1);
    assert_eq!(r["owed_end"]["pushed"], true);
    assert_eq!(
        r["handoff"]["role"]["asked"],
        json!([OTHER_ASK, "evt-ready"])
    );
    let (r, p) = f.accepted(&j);
    assert!(find(&r, "evt.roles.ready").is_some(), "{r}");
    assert_eq!(
        (&p["writes"], &p["session"], &p["start_head"]),
        (&json!(false), &json!("none"), &json!(h1))
    );
    let cp = &p["checkpoint"];
    assert_eq!(
        (&cp["committed"], &cp["pushed"]),
        (&json!(h1), &json!(true))
    );
    assert_eq!(cp["handoff"]["role"]["turn"], FIRST);
    // Without the debt it carries no checkpoint.
    j.as_object_mut().unwrap().remove("owed");
    j["turn_id"] = json!(THIRD);
    let (r, p) = f.accepted(&j);
    assert!(find(&r, "evt.roles.ready").is_some(), "{r}");
    assert!(p.get("checkpoint").is_none());
    assert_eq!(f.run.runs().len(), 1);
}

#[test]
fn an_architects_topic_and_a_close_prepare_too() {
    let f = Fixture::architect();
    let mut j = f.signoff();
    let (r, _) = f.bound(&j, refuse);
    f.held_back(&r, 0);
    for session in ["new", "resume"] {
        let (r, p) = f.accepted(&j);
        assert!(find(&r, "evt.roles.signoff").is_some(), "{r}");
        assert_eq!(
            (&p["writes"], &p["session"], &p["start_head"]),
            (&json!(false), &json!(session), &json!(f.head()))
        );
        j["topic"]["session"] = json!("claude-opus-5-5-[architect-demo#12]");
    }

    let f = Fixture::new();
    let landed = close::landed();
    let removals = || f.removals().len();
    let (r, _) = f.bound(&landed, |_| None);
    f.held_back(&r, 0);
    assert_eq!((removals(), &r["place_removed"]), (0, &json!(false)));
    let mut unpaid = landed.clone();
    unpaid["handoff"]["record"]["role"]["owed"] = json!(true);
    let (r, _) = f.accepted(&unpaid);
    assert_eq!((removals(), &r["outcome"]), (0, &json!("failed")));
    assert_ne!(r["messages"], json!([]));
    let (r, p) = f.bound(&landed, |p| {
        assert_eq!(removals(), 0);
        accept(p)
    });
    assert_eq!((removals(), &r["place_removed"]), (1, &json!(true)));
    assert_eq!(
        p.unwrap(),
        json!({"turn_id":landed["turn_id"],"binding":landed["binding"]["number"],"writes":false,
            "start_head":null,"session":"none"})
    );
}
