//! Workers bound to a task and the topics of a control seat, on the memory
//! hub. A shell script stands in for `roles` and for a seat adaptor.
use super::*;
use hgl_ai_kit::hub::{Answer, Seat};
use std::collections::BTreeMap;

#[cfg(feature = "integration")]
#[path = "deputy.rs"]
mod deputy;
#[cfg(feature = "integration")]
#[path = "gather.rs"]
mod gather;
#[cfg(feature = "integration")]
#[path = "given_up.rs"]
mod given_up;
#[path = "handover.rs"]
mod handover;
#[path = "idle.rs"]
mod idle;
#[cfg(feature = "integration")]
#[path = "logins.rs"]
mod logins;
#[cfg(feature = "integration")]
#[path = "owner_ways.rs"]
mod owner_ways;
#[path = "settling.rs"]
mod settling;
#[cfg(feature = "integration")]
#[path = "unread.rs"]
mod unread;
#[cfg(feature = "integration")]
#[path = "unreported.rs"]
mod unreported;
#[path = "ways.rs"]
mod ways;

const DOC: &str = "doc.bridge.seat.worker.impl.demo.12";
const HANDOFF: &str = "doc.bridge.handoff.worker.impl.demo.12";
const THREAD: &str = "doc.state.thread.demo.12";
const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";
const H3: &str = "3333333333333333333333333333333333333333";

/// Keeps each request in its run's slot, and answers run N from `answer.N`,
/// else from `answer`, and the desk's from `answer.desk` where that is there. As roles does, it prepares before it acts
/// (cmd.bridge.prepared.v1) and goes on only where the reply accepts that:
/// with `stops.N` it says nothing. The line's reply is kept in `reply.N`. With `hold.N` it then waits
/// for a decision on its stdin.
/// The hosts' scripts share the task's branch: `HEAD` is where the tree
/// stands, `HEAD.forge` the head pushed, `HEAD.last` the last writer. An owed
/// end moves the tree only with a commit: a refusal before the commit names
/// the prior link, and that is no checkpoint (review 12329 item 10).
const SCRIPT: &str = r#"#!/usr/bin/env bash
cd "DIR" || exit 1
# A failed test prints it: the bridge drops the stderr of its commands.
exec 2>> stderr
IFS= read -r -d '' request < "$3"
# Each run takes its own slot, created exclusively (O_EXCL) with its input:
# a directory made at once by two runs can be given to both. Only a slot that is
# there sends it to the next one.
set -C
for ((n = 1; ; n++)); do
  { printf '%s' "$request" > "run.$n"; } 2>/dev/null && break
  [ -e "run.$n" ] || { echo "cannot write run.$n" >&2; exit 1; }
done
set +C
# With `claims`, a run claims the tree as roles does, and a second ends busy.
if [ -f claims ]; then
  mkdir claim 2>/dev/null || { echo '{"outcome":"busy","why":"in-use","messages":[]}'; exit 0; }
  trap 'rmdir claim' EXIT
fi
# The first match of a pattern in a text.
of() { if [[ $1 =~ $2 ]]; then echo "${BASH_REMATCH[1]}"; fi; }
turn=$(of "$request" '"turn_id":"([^"]*)"')
owed=$(of "$request" '"owed":\{[^}]*"turn":"([^"]*)"')
number=$(of "$request" '"binding":\{[^}]*"number":([0-9]+)')
start=$(cat "HEAD" 2>/dev/null || echo "H0")
forge=$(cat "HEAD.forge" 2>/dev/null || echo "H0")
last=$(cat "HEAD.last" 2>/dev/null)
from=answer
if [ -f "answer.$n" ]; then from="answer.$n"; fi
# A turn of the desk can have an answer of its own: a worker's messages are not its to send.
if [ -f answer.desk ] && [[ $request == *'"role":"designer"'* ]]; then from=answer.desk; fi
answer=$(cat "$from")
owed_end=$(of "$answer" '"owed_end":\{([^}]*)\}')
committed=$(of "$owed_end" '"committed":"([0-9a-f]*)"')
fill() {
  local text=$1
  text=${text//TURN_ID/$turn}; text=${text//OWED_ID/$owed}
  echo "${text//START_HEAD/$start}"
}

# The predecessor is recovered first, and what follows starts at its head.
checkpoint=
if [ -n "$committed" ]; then
  start=$committed
  echo "$start" > "HEAD"
  if [[ $owed_end == *'"pushed":true'* ]]; then
    forge=$start; echo "$forge" > "HEAD.forge"; state='"pushed":true'; role=
  else
    state='"pushed":false,"refusal":"declined"'; role=',"owed":true'
  fi
  checkpoint=",\"checkpoint\":{\"turn\":\"$owed\",\"head\":\"$start\",\"committed\":\"$start\",$state,\"handoff\":{\"role\":{\"turn\":\"$last\",\"head\":\"$forge\"$role}}}"
fi

writes=false; session=new; head="\"$start\""
if [[ $request =~ '"binding":{'[^}]*'"session":' ]]; then session=resume; fi
case "$request" in
  # An override, or a passing release test, makes Ready with no model.
  *'"override":{'*) session=none ;;
  *'"kind":"release"'*'"purpose":"ready"'*'"status":"pass"'*) session=none ;;
  *'"role":"implementor"'*) writes=true ;;
  *'"role":"pin-updater"'*) writes=true; session=none ;;
  *'"role":"reviewer"'*) session=new ;;
esac
case "$request" in
  *'"kind":"note.landed"'* | *'"kind":"note.closed"'*)
    writes=false; head=null
    if [[ $request == *'"kind":"worker"'* ]]; then session=none; fi ;;
esac
says="{\"turn_id\":\"$turn\",\"binding\":$number,\"writes\":$writes,\"start_head\":$head,\"session\":\"$session\"$checkpoint}"
# A run alone has nothing to prepare; one that is busy, or that the forge
# stops at the owed end, does not come to it.
case "$request" in *'"notes":['* | *'"override":{'*) ;; *) says=none ;; esac
case "$answer" in *'"outcome":"busy"'* | *'"outcome":"blocked"'*) says=none ;; esac
if [ -n "$owed_end" ] && [[ $answer != *'"run":'* && $answer != *'"round_end":'* ]]; then says=none; fi
if [[ $request != *'"number":'* ]]; then says=none; fi
if [ -f "stops.$n" ]; then says=none; fi
if [ "$says" != none ]; then
  reply=
  if exec 3<> "/dev/tcp/${HGL_AI_NOTE_ENDPOINT/://}"; then
    echo "{\"token\":\"$HGL_AI_NOTE_TOKEN\",\"prepared\":$says}" >&3
    IFS= read -r reply <&3
    exec 3>&-
  fi
  echo "$reply" > "reply.$n"
  case "$reply" in
    '{"accepted":'*"\"turn_id\":\"$turn\""*)
      if [[ $says == *'"writes":true'* ]]; then echo "$turn" > "HEAD.last"; fi ;;
    *)
      # A close says that it left the place (roles, close).
      case "$request" in
        *'"kind":"note.landed"'* | *'"kind":"note.closed"'*)
          echo '{"outcome":"prep-failed","why":"not prepared","place_removed":false,"messages":[]}'
          exit 0 ;;
      esac
      echo "{\"outcome\":\"failed\",\"messages\":[],\"failure\":{\"turn_id\":\"$turn\",\"why\":\"not prepared\",\"ending\":{\"kind\":\"start-failed\",\"why\":\"not prepared\"}}}"
      exit 0 ;;
  esac
fi
# With `sends.N` it first has the bridge send that message, as `hgl-ai` does in a turn.
if [ -f "sends.$n" ]; then
  exec 3<> "/dev/tcp/${HGL_AI_NOTE_ENDPOINT/://}" || exit 1
  echo "{\"token\":\"$HGL_AI_NOTE_TOKEN\",\"send\":$(cat "sends.$n")}" >&3
  IFS= read -r reply <&3
  exec 3>&-
fi
if [ -f "gate.$n" ]; then
  IFS= read -r gate < "gate.$n"
  exec 3<> "/dev/tcp/$gate" || exit 1
  IFS= read -r _ <&3
  exec 3>&-
fi
if [ -f "hold.$n" ]; then read -r line || exit 1; fi
out=$(fill "$answer")
echo "$out"
new=$(of "$out" '"record":\{[^}]*"end_head":"([0-9a-f]*)"')
pushed=$(of "$out" '"round_end":(\{[^}]*"pushed":true)')
if [ -z "$new" ]; then new=$(of "$pushed" '"head":"([0-9a-f]*)"'); fi
if [ -n "$new" ]; then
  echo "$new" > "HEAD"
  if [ -n "$pushed" ]; then echo "$new" > "HEAD.forge"; fi
fi
"#;

/// The task's base: the head of a first writer's tree.
const H0: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Script(
    PathBuf,
    std::sync::Mutex<BTreeMap<usize, std::net::TcpListener>>,
);

impl Script {
    fn new(dir: PathBuf, head: PathBuf, answer: Value) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&dir).unwrap();
        let text = SCRIPT
            .replace("DIR", dir.to_str().unwrap())
            .replace("\"HEAD", &format!("\"{}", head.display()))
            .replace("\"H0\"", &format!("\"{H0}\""));
        std::fs::write(dir.join("program"), text).unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(dir.join("program"), mode).unwrap();
        let script = Self(dir, Default::default());
        script.answers(answer);
        script
    }
    fn program(&self) -> PathBuf {
        self.0.join("program")
    }
    fn answers(&self, answer: Value) {
        std::fs::write(self.0.join("answer"), format!("{answer}\n")).unwrap();
    }
    fn answer(&self, run: usize, answer: Value) {
        std::fs::write(self.0.join(format!("answer.{run}")), format!("{answer}\n")).unwrap();
    }
    /// What each run of the desk answers, whatever its number.
    fn desk_answers(&self, answer: Value) {
        std::fs::write(self.0.join("answer.desk"), format!("{answer}\n")).unwrap();
    }
    /// Run N stops before it prepares.
    fn stops(&self, run: usize) {
        std::fs::write(self.0.join(format!("stops.{run}")), "").unwrap();
    }
    /// Each run claims the tree for itself.
    fn claims(&self) {
        std::fs::write(self.0.join("claims"), "").unwrap();
    }
    /// The reply to what run N prepared, once that run has ended.
    fn reply(&self, run: usize) -> Value {
        let reply = std::fs::read_to_string(self.0.join(format!("reply.{run}"))).unwrap();
        serde_json::from_str(&reply).unwrap()
    }
    /// Run N's reply goes into a pipe, for [`Self::replied`].
    fn pipes_reply(&self, run: usize) {
        let path = self.0.join(format!("reply.{run}"));
        let path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: `path` is a C string that lives through the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }
    /// The reply to what run N prepared, while that run still goes on: this waits until the
    /// run has written it, and fails at once if a turn crashes without a result.
    async fn replied(&self, hub: &MemoryHub, run: usize) -> Value {
        use tokio::{
            io::{AsyncBufReadExt, BufReader},
            net::unix::pipe,
        };
        let path = self.0.join(format!("reply.{run}"));
        let rx = pipe::OpenOptions::new().open_receiver(&path).unwrap();
        // Keep a write handle open so reading waits instead of seeing EOF before the run opens it.
        let _keep = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let mut reader = BufReader::new(rx);
        let mut line = String::new();
        tokio::select! {
            biased;
            read = reader.read_line(&mut line) => {
                read.unwrap();
                serde_json::from_str(&line).unwrap()
            }
            () = hub.until(|h| turn_crashed(h).is_some()) => {
                panic!("{}", turn_crashed(hub).unwrap());
            }
        }
    }
    fn hold(&self, run: usize) {
        std::fs::write(self.0.join(format!("hold.{run}")), "").unwrap();
    }
    /// Hold run N after preparation until [`Self::release`] opens its gate.
    fn gate(&self, run: usize) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        std::fs::write(
            self.0.join(format!("gate.{run}")),
            format!("{}/{}\n", addr.ip(), addr.port()),
        )
        .unwrap();
        self.1.lock().unwrap().insert(run, listener);
    }
    async fn release(&self, hub: &MemoryHub, run: usize) {
        use tokio::io::AsyncWriteExt;
        let listener = self
            .1
            .lock()
            .unwrap()
            .remove(&run)
            .expect("missing gate listener");
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::select! {
            biased;
            accepted = listener.accept() => {
                let (mut stream, _) = accepted.unwrap();
                let _ = stream.write_all(b"\n").await;
            }
            () = hub.until(|h| turn_crashed(h).is_some()) => {
                panic!("{}", turn_crashed(hub).unwrap());
            }
        }
    }
    /// Run N has the bridge send `message` while it runs.
    fn sends(&self, run: usize, message: Value) {
        std::fs::write(self.0.join(format!("sends.{run}")), message.to_string()).unwrap();
    }
    /// The requests in run order. Overlapping runs take separate slots
    /// (review 12329 item 13); a stopped bridge can leave one unwritten.
    fn runs(&self) -> Vec<Value> {
        let mut slots: Vec<(u64, PathBuf)> = std::fs::read_dir(&self.0)
            .unwrap()
            .filter_map(|e| {
                let path = e.ok()?.path();
                let n = path
                    .file_name()?
                    .to_str()?
                    .strip_prefix("run.")?
                    .parse()
                    .ok()?;
                Some((n, path))
            })
            .collect();
        slots.sort();
        slots
            .into_iter()
            .filter_map(|(_, request)| {
                serde_json::from_str(&std::fs::read_to_string(request).ok()?).ok()
            })
            .collect()
    }
}

/// A writer's turn that commits `head`, which the forge takes.
fn wrote(head: &str) -> Value {
    json!({"outcome":"clean","messages":[],
        "handoff":{"model":{"turn":"TURN_ID","done":"written"},
            "role":{"turn":"TURN_ID","head":head,"commits":[head],"asked":[]}},
        "round_end":{"head":head,"branch":"task","pushed":true,"commits":[head]},
        "record":record(head, true),
        "run":{"session":"model-a-[impl-demo#12]","result_ok":true}})
}

/// The versions of the context layers that a turn's result names.
fn versions() -> Value {
    json!({"core":H1,"project":H2,"role":H3})
}

/// `result`, of a session that has those versions.
fn layered(mut result: Value) -> Value {
    result["layers"] = versions();
    result
}

/// Roles' record of a writer's run that committed `head` (roles, record).
fn record(head: &str, pushed: bool) -> Value {
    let mut record = json!({"phase":"ended","id":"TURN_ID","host":PLAYED_HOST,
        "seat":worker("impl"),"started_at":"20261218T000000Z","notes":[],
        "ended_at":"20261218T000000Z","duration_ms":0,
        "outcome":if pushed { "clean" } else { "failed" },
        "start_head":"START_HEAD","can_write":true,"family":"gpt",
        "account":"login","runtime":"codex","model":"model-a","end_head":head,
        "forge_has":pushed});
    if !pushed {
        record["owed_host"] = json!(PLAYED_HOST);
    }
    record
}

fn failed(mut result: Value) -> Value {
    result["outcome"] = json!("failed");
    result["messages"] = json!([]);
    result["failure"] = json!({"turn_id":"TURN_ID","why":"push refused",
        "ending":{"kind":"crashed","why":"push refused"}});
    result
}

/// A writer's turn that commits `head`, which the forge refuses.
fn refused(head: &str) -> Value {
    failed(
        json!({"round_end":{"head":head,"pushed":false,"refusal":"hook declined","commits":[head]},
        "record":record(head, false),
        "run":{"session":"model-a-[impl-demo#12]","result_ok":true}}),
    )
}

/// The owed round end, as a run alone or a note's turn states it.
fn paid(head: &str, pushed: bool) -> Value {
    let mut end = json!({"turn":"OWED_ID","head":head,"pushed":pushed,"commits":[head],
        "committed":head});
    if !pushed {
        end["refusal"] = json!("hook declined again");
    }
    end
}

const ASK: &str = "req-0104-7c1e";

/// An accepted build of the task that is awaited.
fn build(id: &str) -> Value {
    json!({"id":id,"kind":"build","turn":"20261217T000000Z-gone",
        "task":{"repo":"demo","issue":12}})
}

/// A run alone that pays the debt it was given.
fn alone(head: &str) -> Value {
    json!({"outcome":"clean","messages":[],"owed_end":paid(head, true)})
}

/// The note that each run was started with, none for a run alone.
fn notes_of(runs: &[Value]) -> Vec<Value> {
    let id = |r: &Value| r["notes"][0]["note"]["env"]["id"].clone();
    runs.iter().map(id).collect()
}

/// A turn that ran no model and wrote nothing.
fn quiet() -> Value {
    json!({"outcome":"clean","messages":[]})
}

fn worker(role: &str) -> Seat {
    Seat::Worker {
        role: role.into(),
        repo: "demo".into(),
        issue: 12,
    }
}

/// What the notifier wakes the deputy with (note.wake.v1).
fn wake() -> Value {
    json!({"event":{"kind":"evt.deploy.rolled_back","id":"evt-1",
        "title":"The owner unit was rolled back","link":"https://console.example/deploy"},
        "stage":"beside"})
}

fn worker_rules() -> Value {
    let mut rules = rules(json!([]));
    rules["accounts"]["other"] = json!({"host":"second","user":own(),"runtime":"claude"});
    rules["models"] = json!({"model-a":{"family":"gpt"},"model-b":{"family":"claude"}});
    let models = json!([{"model":"model-a","accounts":["login"]},
        {"model":"model-b","accounts":["other"]}]);
    rules["mix"] = ["impl", "review", "debug", "test"]
        .into_iter()
        .map(|role| json!({"role":role,"class":"standard","models":models}))
        .collect();
    rules
}

struct W {
    h: H,
    roles: Script,
    adaptor: Script,
}

impl W {
    async fn new() -> Self {
        let mut h = H::new(json!([])).await;
        h.change(worker_rules()).await;
        let mut first = thread(12);
        first["parts"] = json!(2);
        let comment = json!({"id":7,"author":"owner","body":"Keep the flag."});
        let state = h.p.connect(&h.p.identity("state"));
        let at = state.doc_get(THREAD).await.unwrap().unwrap().revision;
        state.doc_update(THREAD, first, at).await.unwrap();
        let more = json!({"repo":"demo","issue":12,"part":2,"comments":[comment],
            "folded":thread(12)["folded"]});
        state
            .doc_create(&format!("{THREAD}.2"), more)
            .await
            .unwrap();
        let roles = Script::new(
            h.opts.data_dir.join("roles"),
            h.opts.data_dir.join("head"),
            wrote(H1),
        );
        let adaptor = Script::new(
            h.opts.data_dir.join("adaptor"),
            h.opts.data_dir.join("adaptor-head"),
            json!({"forgotten":true}),
        );
        h.opts.roles = roles.program();
        h.opts.adaptors = ["codex", "claude"]
            .map(|runtime| (runtime.to_owned(), adaptor.program()))
            .into();
        Self { h, roles, adaptor }
    }

    /// A bridge on a plain connection, so a request goes to the host it names.
    async fn start(&self) -> Running {
        self.start_as(self.h.opts.clone()).await
    }
    async fn start_as(&self, opts: Options) -> Running {
        let hub = self.h.p.hub.connect(&format!("bridge.{}", opts.host));
        Bridge::start(std::sync::Arc::new(hub), opts, self.h.p.clock.now(), None)
            .await
            .unwrap()
    }

    /// The bridge of the other host, with a `roles` of its own.
    async fn second(&self) -> (Running, Script) {
        let mut opts = on(&self.h.opts, "second");
        opts.data_dir.push("second");
        let head = self.h.opts.data_dir.join("head");
        let roles = Script::new(opts.data_dir.join("roles"), head, wrote(H2));
        opts.roles = roles.program();
        (self.start_as(opts).await, roles)
    }

    async fn ask(&self, body: Value) -> Value {
        let hub = self.h.p.connect("coordinator");
        let until = self.h.p.clock.now() + chrono::Duration::seconds(60);
        match hub
            .request(Draft::new("req.bridge.bind", body), until)
            .await
            .unwrap()
        {
            Answer::Reply(m) => m.body,
            Answer::NoAnswer { .. } => panic!("no answer"),
        }
    }

    async fn bind(&self, role: &str, number: u64) {
        let reply = self.ask(here(role, number)).await;
        assert_eq!(reply["state"], "done", "{reply}");
    }

    async fn note(&self, role: &str, id: &str, kind: &str, body: Value) -> Place {
        let note = Draft::new(kind, body).id(id).about(demo());
        let hub = self.h.p.connect("coordinator");
        hub.send_note_to(&worker(role), note).await.unwrap().place
    }

    async fn assign(&self, id: &str) -> Place {
        self.note("impl", id, "note.assign", json!({"text":"work"}))
            .await
    }

    async fn end_turn(&self, turn: &Value) {
        let body = json!({"turn":turn,"decision":{"action":"end"},"reason":"go on"});
        let hub = self.h.p.connect("operator");
        let until = self.h.p.clock.now() + chrono::Duration::seconds(60);
        let Answer::Reply(m) = hub
            .request(Draft::new("req.bridge.run", body), until)
            .await
            .unwrap()
        else {
            panic!("no answer")
        };
        assert_eq!(m.body["state"], "accepted");
    }

    /// Step the clock `n` beats. Each beat writes the control seat's lease.
    async fn beats(&self, n: usize) {
        for _ in 0..n {
            let seen = self.h.p.hub.writes().len();
            self.h.p.clock.advance(chrono::Duration::seconds(31));
            let wrote = |hub: &MemoryHub| {
                all_started(hub);
                hub.writes().len() > seen
            };
            self.h.p.hub.until(wrote).await;
        }
    }

    /// Wait for the newest write of a document that `ready` takes.
    async fn until(&self, name: &str, ready: impl Fn(&Value) -> bool) -> Value {
        self.h
            .p
            .hub
            .until(|hub| {
                all_started(hub);
                hub.writes()
                    .iter()
                    .rev()
                    .find(|w| w.name == name)
                    .is_some_and(|w| ready(&w.value))
            })
            .await;
        self.h.doc(name).await
    }

    /// Wait for each host's own copy of a note to be acknowledged: their
    /// inboxes are separate durables.
    async fn acked_by(&self, place: &Place, hosts: usize) {
        let acks = |hub: &MemoryHub| hub.events(place).iter().filter(|e| **e == Ev::Ack).count();
        let done = |hub: &MemoryHub| {
            all_started(hub);
            acks(hub) >= hosts
        };
        self.h.p.hub.until(done).await;
        assert_eq!(acks(&self.h.p.hub), hosts);
    }

    /// The bridge of `host` as a writer of a document, between two of the
    /// bridge's own writes.
    async fn amend(&self, host: &str, name: &str, change: impl FnOnce(&mut Value)) {
        use hgl_ai_kit::Hub;
        let hub = self.h.p.hub.connect(&format!("bridge.{host}"));
        let live = hub.doc_get(name).await.unwrap().unwrap();
        let mut next = live.value;
        change(&mut next);
        hub.doc_update(name, next, live.revision).await.unwrap();
    }

    /// The builder's answer to the ask `ask` of a seat.
    async fn built(&self, to: &Seat, id: &str, ask: &str) -> Place {
        let about = kit::About {
            ask: Some(ask.into()),
            ..demo()
        };
        let body = self.build_of(to, ask).await;
        let note = Draft::new("note.build", body).id(id).about(about);
        let hub = self.h.p.connect("builder");
        hub.send_note_to(to, note).await.unwrap().place
    }

    /// The record of the build that answers `ask`, and its note's body.
    async fn build_of(&self, to: &Seat, ask: &str) -> Value {
        let name = match to {
            Seat::Control { name } => format!("doc.bridge.seat.control.{name}"),
            _ => format!("doc.bridge.seat.{}", to.key().unwrap()),
        };
        let hub = self.h.p.connect(&self.h.p.identity("bridge"));
        let doc = hub.doc_get(&name).await.unwrap();
        let row = doc
            .and_then(|d| {
                let rows = d.value["asks"].as_array()?;
                rows.iter().find(|a| a["id"] == ask).cloned()
            })
            .unwrap_or_else(|| json!({}));
        builder_wrote(&self.h.p, &json!(to), ask, &row, "pass").await
    }

    /// The implementor's first turn, cut by a stop of the bridge, with the
    /// build `ASK` awaited. Its slot is run 1.
    async fn cut_waiting(&self, running: Running) -> Value {
        self.roles.hold(1);
        self.assign("cut").await;
        self.h
            .p
            .hub
            .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
            .await;
        running.stop().await.unwrap();
        // The command may not have taken its slot before the stop.
        std::fs::write(self.roles.0.join("run.1"), "{}").unwrap();
        std::fs::remove_file(self.roles.0.join("hold.1")).unwrap();
        self.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([build(ASK)]))
            .await;
        self.h.doc(DOC).await["turn"].clone()
    }

    /// The pushes that State shows the task waiting for: an end that says the
    /// forge lacks its head opens one, whatever the turn may write, and its
    /// done closes it (units/state/src/tasks.rs `Wait::Push`).
    fn push_waits(&self) -> std::collections::BTreeSet<String> {
        let mut waits = std::collections::BTreeSet::new();
        for turn in self.h.events("evt.bridge.turn") {
            match turn.body["phase"].as_str() {
                Some("ended" | "failed") if turn.body["forge_has"] == false => {
                    waits.insert(turn.env.id.clone());
                }
                Some("round-end-done") => {
                    waits.remove(turn.body["from_turn"].as_str().unwrap());
                }
                _ => {}
            }
        }
        waits
    }

    fn turns(&self, phase: &str) -> Vec<Message> {
        let mut turns = self.h.events("evt.bridge.turn");
        turns.retain(|t| t.body["phase"] == phase);
        turns
    }

    fn seats(&self, state: &str) -> Vec<Value> {
        self.h
            .events("evt.bridge.seat")
            .into_iter()
            .filter(|e| e.body["state"] == state)
            .map(|e| e.body)
            .collect()
    }

    fn check(&mut self) {
        self.h.check();
        self.check_turns();
    }

    fn check_turns(&self) {
        assert!(self.h.p.hub.refused_reads().is_empty());
        let turns = self.h.events("evt.bridge.turn");
        for turn in &turns {
            assert!(state_reads(&turn.body), "{}", turn.body);
        }
        let pairs: Vec<_> = turns
            .iter()
            .map(|t| (t.env.id.clone(), t.body.clone()))
            .collect();
        if let Err(why) = writer_pairs(&pairs) {
            panic!("the coordinator refuses the writer events: {why}");
        }
    }
}

/// The coordinator's pair rules for writer evidence
/// (units/coordinator/src/writers.rs `record` and `chain`): a writing start
/// and its end agree, each writing end has a start head and a resolved end
/// head, and a writing start has a writing end. A round end still owed at
/// the end of a test is no conflict.
fn writer_pairs(events: &[(String, Value)]) -> Result<(), String> {
    let mut starts = BTreeMap::new();
    let mut ends = BTreeMap::new();
    let mut done = BTreeMap::new();
    for (event, b) in events {
        let (table, key) = if b["phase"] == "round-end-done" {
            (&mut done, b["from_turn"].as_str().unwrap().to_owned())
        } else if b["can_write"] != true {
            continue;
        } else if b["phase"] == "started" {
            (&mut starts, b["id"].as_str().unwrap().to_owned())
        } else {
            (&mut ends, event.clone())
        };
        if let Some(previous) = table.insert(key, b.clone())
            && &previous != b
        {
            return Err(format!("conflicting turn evidence: {previous} and {b}"));
        }
    }
    if let Some(id) = done.keys().find(|id| !ends.contains_key(*id)) {
        return Err(format!("missing owing turn {id}"));
    }
    let field = |v: &Value, k: &str| v.get(k).cloned().unwrap_or(Value::Null);
    let mut completed = std::collections::BTreeSet::new();
    let mut tips = BTreeMap::new();
    for (id, turn) in &ends {
        let began = starts.get(turn["id"].as_str().unwrap());
        if !completed.insert(turn["id"].clone().to_string()) {
            return Err(format!("two ends of {}", turn["id"]));
        }
        if let Some(s) = began {
            for k in [
                "task",
                "host",
                "model",
                "role",
                "seat",
                "family",
                "binding",
                "start_head",
            ] {
                if field(s, k) != field(turn, k) {
                    return Err(format!("conflicting writer turn on {k}: {s} and {turn}"));
                }
            }
            if s["from_turn"].is_string()
                && turn["from_turn"].is_string()
                && s["from_turn"] != turn["from_turn"]
            {
                return Err(format!("conflicting writer turn on from_turn: {turn}"));
            }
        }
        if turn["task"].is_null() || turn["binding"].as_u64().unwrap_or(0) == 0 {
            return Err(format!("missing turn task or binding: {turn}"));
        }
        if !turn["start_head"].is_string() {
            return Err(format!("missing turn start head: {turn}"));
        }
        let end = match (turn["forge_has"].as_bool(), done.get(id)) {
            (Some(true), None) => turn["end_head"].clone(),
            (Some(false), Some(d))
                if turn["end_head"].is_string() && turn["end_head"] != d["end_head"] =>
            {
                return Err(format!("changed committed tip: {turn} and {d}"));
            }
            (Some(false), Some(d))
                if ["id", "host", "seat", "binding", "family", "task"]
                    .iter()
                    .all(|k| field(turn, k) == field(d, k)) =>
            {
                d["end_head"].clone()
            }
            (Some(false), None) => continue,
            _ => return Err(format!("missing or conflicting round end: {turn}")),
        };
        if !end.is_string() {
            return Err(format!("missing turn end head: {turn}"));
        }
        tips.insert(id.clone(), end);
        if turn["seat"]["role"] == "pin" && turn["family"].is_null() && turn["model"].is_null() {
            continue;
        }
        if !turn["family"].is_string() || !turn["model"].is_string() {
            return Err(format!("unknown writer family or model: {turn}"));
        }
    }
    let open: Vec<_> = starts
        .iter()
        .filter(|(id, _)| !completed.contains(&json!(id).to_string()))
        .map(|(id, _)| id.clone())
        .collect();
    let running = |id: &String| {
        events
            .iter()
            .all(|(_, b)| b["id"] != id.as_str() || b["phase"] == "started")
    };
    if let Some(id) = open.iter().find(|id| !running(id)) {
        return Err(format!("missing writer end of {id}"));
    }
    // Each writer that takes up a predecessor starts at the head that the
    // predecessor's link left. One still owed at the end of a test is open.
    for turn in ends.values() {
        let began = starts.get(turn["id"].as_str().unwrap());
        let Some(from) = turn["from_turn"]
            .as_str()
            .or_else(|| began.and_then(|s| s["from_turn"].as_str()))
        else {
            continue;
        };
        match tips.get(from) {
            Some(tip) if *tip == turn["start_head"] => {}
            Some(tip) => return Err(format!("stale successor of {from} at {tip}: {turn}")),
            // Still owed: a successor starts at its committed head, where
            // there is one.
            None if ends.get(from).is_some_and(|p| {
                !done.contains_key(from)
                    && (!p["end_head"].is_string() || p["end_head"] == turn["start_head"])
            }) => {}
            _ => return Err(format!("missing prior writer turn {from}: {turn}")),
        }
    }
    Ok(())
}

/// The mirror refuses what the reader refuses: a done that moves an owing
/// end's committed head, and a successor that starts elsewhere than its
/// predecessor's tip (review 12329 item 10).
#[test]
fn the_writer_mirror_refuses_a_moved_tip_and_a_stale_successor() {
    let turn = |id: &str, start: &str, end: Option<&str>, forge: bool, from: Option<&str>| {
        let mut b = json!({"phase":"ended","id":id,"host":"h","seat":worker("impl"),
            "task":{"repo":"demo","issue":12},"binding":1,"family":"gpt","model":"m",
            "can_write":true,"start_head":start,"forge_has":forge});
        if let Some(end) = end {
            b["end_head"] = json!(end);
        }
        if let Some(from) = from {
            b["from_turn"] = json!(from);
        }
        b
    };
    let done = |from: &str, head: &str| {
        json!({"phase":"round-end-done","id":"a","host":"h","seat":worker("impl"),
            "task":{"repo":"demo","issue":12},"binding":1,"family":"gpt",
            "end_head":head,"forge_has":true,"from_turn":from})
    };
    let owing = ("ea".to_owned(), turn("a", H0, Some(H1), false, None));
    let at = |head: &str| ("eb".to_owned(), turn("b", head, Some(H3), true, Some("ea")));
    let paid = |head: &str| ("da".to_owned(), done("ea", head));
    assert_eq!(writer_pairs(&[owing.clone(), paid(H1), at(H1)]), Ok(()));
    let moved = writer_pairs(&[owing.clone(), paid(H2), at(H2)]).unwrap_err();
    assert!(moved.starts_with("changed committed tip"), "{moved}");
    let stale = writer_pairs(&[owing.clone(), paid(H1), at(H0)]).unwrap_err();
    assert!(stale.starts_with("stale successor"), "{stale}");
    // Still owed: a successor at another head than the committed one.
    let early = writer_pairs(&[owing.clone(), at(H2)]).unwrap_err();
    assert!(early.starts_with("missing prior writer turn"), "{early}");
    // An uncommitted debt has no head until its done states one.
    let open = ("ea".to_owned(), turn("a", H0, None, false, None));
    assert_eq!(writer_pairs(&[open.clone(), paid(H2), at(H2)]), Ok(()));
    let stale = writer_pairs(&[open, paid(H2), at(H0)]).unwrap_err();
    assert!(stale.starts_with("stale successor"), "{stale}");
}

/// The reader's rule for a turn event (units/state/src/lib.rs `valid_turn`):
/// a run with no note emits only its end.
/// A close run again has none either, and its start is stated all the same,
/// since it prepared (cmd.bridge.prepared.v1): State sets that start aside and
/// takes the end.
fn state_reads(b: &Value) -> bool {
    let rows = |v: &Value| v.as_array().map_or(0, Vec::len);
    if b["phase"] == "started" && b["can_write"] == false && rows(&b["notes"]) == 0 {
        return b["family"].is_null() || b["seat"]["kind"] == "topic";
    }
    if rows(&b["notes"]) == 0 {
        return b["note"].is_null()
            && rows(&b["trigger"]) == 0
            && matches!(
                b["phase"].as_str(),
                Some("ended" | "failed" | "round-end-done")
            )
            && !(b["override"].is_string() && b["from_turn"].is_string());
    }
    !b["override"].is_string() && b["phase"] != "round-end-done"
}

fn here(role: &str, number: u64) -> Value {
    json!({"worker":worker(role),"number":number,"account":"login","model":"model-a",
        "host":PLAYED_HOST,"step":format!("dec-{role}-{number}")})
}

fn there(role: &str, number: u64) -> Value {
    json!({"worker":worker(role),"number":number,"account":"other","model":"model-b",
        "host":"second","step":format!("dec-{role}-{number}")})
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bind_writes_only_the_next_number_and_a_login_that_fits() {
    let mut w = W::new().await;
    let running = w.start().await;
    let refused = |reply: Value, why: &str| {
        assert_eq!(reply["state"], "refused");
        let reason = reply["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
    };
    refused(w.ask(here("impl", 2)).await, "next binding is 1");
    let with = |key: &str, value: Value| {
        let mut body = here("impl", 1);
        body[key] = value;
        body
    };
    refused(w.ask(with("account", json!("other"))).await, "not on");
    refused(w.ask(with("model", json!("model-x"))).await, "no family");
    refused(w.ask(with("model", json!("model-b"))).await, "the mix");
    let mut login = here("impl", 1);
    login.as_object_mut().unwrap().remove("account");
    refused(w.ask(login).await, "invalid bind");
    let control = with("worker", json!({"kind":"control","name":"desk"}));
    refused(w.ask(control).await, "invalid bind");
    let pin = json!({"worker":worker("pin"),"number":1,"host":PLAYED_HOST,"step":"dec-pin"});
    let mut with_login = pin.clone();
    with_login["account"] = json!("login");
    with_login["model"] = json!("model-a");
    refused(w.ask(with_login).await, "invalid bind");
    let bound = |hub: &MemoryHub| hub.writes().iter().any(|w| w.name.contains(".worker."));
    assert!(!bound(&w.h.p.hub));

    w.bind("impl", 1).await;
    let doc = w.h.doc(DOC).await;
    let binding = &doc["bindings"][0];
    assert_eq!(binding["account"], "login");
    assert_eq!(binding["model"], "model-a");
    assert_eq!(binding["level"], "task-only");
    assert_eq!(
        binding["level_reason"],
        "first binding: no session before it"
    );
    assert_eq!(binding["proven"], false);
    // Asked again for the step, it writes nothing twice.
    let writes = |w: &W| w.h.p.hub.writes().iter().filter(|x| x.name == DOC).count();
    let before = writes(&w);
    w.bind("impl", 1).await;
    assert_eq!(writes(&w), before);
    // A number made void is never written, and the next bind skips it.
    let void = json!({"worker":worker("impl"),"number":2,"host":PLAYED_HOST,"step":"dec-void",
        "void":true});
    assert_eq!(w.ask(void.clone()).await["state"], "done");
    assert_eq!(w.ask(void).await["state"], "done");
    refused(w.ask(here("impl", 2)).await, "void");
    w.bind("impl", 3).await;
    // The unproven binding is written over, and the document says so.
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["voided"], json!([2]));
    assert_eq!(doc["bindings"][0]["void"], true);

    assert_eq!(w.ask(pin).await["state"], "done");
    let doc = w.h.doc("doc.bridge.seat.worker.pin.demo.12").await;
    let binding = &doc["bindings"][0];
    assert_eq!(binding["proven"], true);
    for key in ["account", "model", "level", "session"] {
        assert!(binding.get(key).is_none(), "{key}");
    }
    let bound = w.seats("bound");
    assert_eq!(bound.len(), 3);
    assert_eq!(bound[0]["binding"]["number"], 1);
    assert_eq!(bound[0]["binding"]["level"], "task-only");
    assert_eq!(bound[0]["family"], "gpt");
    assert_eq!(bound[2]["role"], "pin-updater");
    assert!(bound[2].get("account").is_none() && bound[2].get("family").is_none());
    // Its turn has no login either, and still writes the task's branch.
    let mut pinned = wrote(H1);
    pinned.as_object_mut().unwrap().remove("run");
    pinned["handoff"].as_object_mut().unwrap().remove("model");
    w.roles.answers(pinned);
    let place = w
        .note("pin", "bump", "note.assign", json!({"text":"bump"}))
        .await;
    w.h.ack(&place).await;
    let request = &w.roles.runs()[0];
    assert_eq!(request["role"], "pin-updater");
    assert_eq!(request["binding"]["number"], 1);
    let start = w.turns("started").pop().unwrap().body;
    let end = w.turns("ended").pop().unwrap().body;
    for half in [&start, &end] {
        assert_eq!(half.get("family"), Some(&Value::Null));
        assert_eq!(half["can_write"], true);
        assert_eq!(half["start_head"], H0);
    }
    assert_eq!(end["end_head"], H1);
    for key in ["account", "model"] {
        assert!(request["binding"].get(key).is_none() && end.get(key).is_none());
    }
    assert!(request.get("thread").is_none());
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_workers_turns_run_under_its_binding_and_hand_over_by_record() {
    let mut w = W::new().await;
    w.roles.answer(1, layered(wrote(H1)));
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.roles.answers(wrote(H2));
    let next = w.assign("next").await;
    w.h.ack(&next).await;

    let runs = w.roles.runs();
    assert_eq!(runs.len(), 2);
    let request = &runs[0];
    assert_eq!(request["seat"], json!(worker("impl")));
    assert_eq!(request["role"], "implementor");
    assert_eq!(
        request["target"],
        json!({"kind":"tree","repo":"demo","issue":12})
    );
    assert_eq!(request["binding"]["number"], 1);
    assert_eq!(request["binding"]["account"], "login");
    assert_eq!(request["binding"]["family"], "gpt");
    // A new session starts from the task's text, whole though it has parts.
    assert_eq!(
        request["thread"]["text"]["comments"][0]["body"],
        "Keep the flag."
    );
    for key in ["history", "handoff", "owed", "layers"] {
        assert!(request.get(key).is_none(), "{key}");
    }
    let request = &runs[1];
    assert_eq!(request["binding"]["session"], "model-a-[impl-demo#12]");
    assert_eq!(request["layers"], versions());
    // Beside the saved session the author has the thread, with what was said
    // since, and not the notes that the session has read.
    assert_eq!(request["thread"], runs[0]["thread"]);
    assert!(request.get("history").is_none());
    assert_eq!(request["handoff"]["record"]["role"]["head"], H1);

    let (started, ended) = (w.turns("started"), w.turns("ended"));
    assert_eq!((started.len(), ended.len()), (2, 2));
    assert_eq!(started[1].body["start_head"], H1);
    let (one, two) = (&ended[0].body, &ended[1].body);
    for (key, value) in [
        ("family", json!("gpt")),
        ("binding", json!(1)),
        ("account", json!("login")),
        ("can_write", json!(true)),
        ("end_head", json!(H1)),
        ("forge_has", json!(true)),
        ("task", json!({"repo":"demo","issue":12})),
    ] {
        assert_eq!(one[key], value, "{key}");
    }
    assert_eq!(one["notes"][0]["from"], "coordinator");
    assert_eq!(two["start_head"], H1);
    assert_eq!(two["end_head"], H2);

    let doc = w.h.doc(DOC).await;
    let binding = &doc["bindings"][0];
    assert_eq!(binding["proven"], true);
    assert_eq!(binding["proven_by"], doc["turns"][0]["id"]);
    assert_eq!(doc["handoff"]["turn"], two["id"]);
    // The record is written before the write that ends the turn names it.
    let writes = w.h.p.hub.writes();
    let at =
        |ready: &dyn Fn(&kit::hub::memory::Write) -> bool| writes.iter().position(ready).unwrap();
    let record = at(&|x| x.name == HANDOFF && x.value["role"]["head"] == H2);
    let end = at(&|x| x.name == DOC && x.value["handoff"] == doc["handoff"]);
    assert!(record < end);
    for note in w.h.events("evt.bridge.note") {
        assert_eq!(note.body["kind"], "note.assign");
        assert_eq!(note.body["sender"], "coordinator");
    }
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_start_and_a_bind_cannot_both_be_written() {
    // The bind's write comes between the read and the write of the start.
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    let start = w.h.p.hub.gate(&format!("put:{DOC}"));
    let place = w.assign("raced").await;
    start.reached().await;
    let reply = w.ask(there("impl", 2)).await;
    assert_eq!(reply["state"], "done", "{reply}");
    start.open();
    let doc = w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    assert!(w.roles.runs().is_empty());
    assert_eq!(theirs.runs().len(), 1);
    assert_eq!(doc["turns"].as_array().unwrap().len(), 1);
    assert_eq!(doc["turns"][0]["body"]["binding"], 2);
    assert_eq!(doc["turns"][0]["body"]["host"], "second");
    assert!(!w.h.p.hub.events(&place).is_empty());
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();

    // The start comes between the read and the write of the bind.
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    let bind = w.h.p.hub.gate(&format!("put:{DOC}"));
    let answer = w.ask(there("impl", 2));
    let race = async {
        bind.reached().await;
        w.assign("raced").await;
        let doc = w.until(DOC, |d| d.get("turn").is_some()).await;
        bind.open();
        doc
    };
    let (reply, doc) = tokio::join!(answer, race);
    assert_eq!(reply["state"], "refused");
    let turn = &doc["turn"]["id"];
    let why = reply["reason"].as_str().unwrap();
    assert!(why.contains(turn.as_str().unwrap()), "{why}");
    w.end_turn(turn).await;
    w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    assert!(theirs.runs().is_empty());
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_later_binding_is_proven_by_a_model_result_before_the_first_copy_goes() {
    let mut w = W::new().await;
    w.roles.answer(1, layered(wrote(H1)));
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let reply = w.ask(there("impl", 2)).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["bindings"][1]["level"], "task-only");
    assert!(doc["bindings"][1]["level_reason"].is_string());
    assert_eq!(doc["bindings"][0]["layers"], versions());
    for key in ["session", "layers"] {
        assert!(doc["bindings"][1].get(key).is_none(), "{key}");
    }

    // No result of the model: the binding stays unproven.
    let mut empty = wrote(H2);
    empty["run"]["result_ok"] = json!(false);
    theirs.answer(1, empty);
    w.assign("unproven").await;
    let doc = w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    assert_eq!(doc["bindings"][1]["proven"], false);
    assert!(w.adaptor.runs().is_empty());
    let request = &theirs.runs()[0];
    // The hub still holds the first turn's note, and gives it whole.
    assert_eq!(request["history"].as_array().unwrap().len(), 1);
    assert_eq!(request["history"][0]["env"]["id"], "first");
    assert_eq!(request["handoff"]["record"]["model"]["done"], "written");
    assert!(request["thread"].is_object());
    assert_eq!(request["binding"]["level"], "task-only");
    // Its session is new, so it starts from the layers of `main`.
    assert!(request.get("layers").is_none());

    w.assign("proven").await;
    let doc = w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
    assert_eq!(doc["bindings"][1]["proven"], true);
    assert_eq!(doc["bindings"][1]["proven_by"], doc["turns"][2]["id"]);
    assert_eq!(doc["bindings"][1]["released"], false);
    assert_eq!(
        w.adaptor.runs(),
        [json!({"account":"login","binding":{"seat":worker("impl"),"number":1}})]
    );
    let released = w.seats("released");
    assert_eq!(released.len(), 1);
    assert_eq!(
        released[0]["binding"],
        json!({"number":1,"host":PLAYED_HOST})
    );
    // No note of the second binding started a turn on the first host.
    assert_eq!(w.roles.runs().len(), 1);
    for turn in w.turns("started") {
        let host = if turn.body["binding"] == 1 {
            PLAYED_HOST
        } else {
            "second"
        };
        assert_eq!(turn.body["host"], host);
    }
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_owed_round_end_runs_alone_and_holds_the_tree() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, _theirs) = w.second().await;
    w.bind("impl", 1).await;
    w.bind("review", 1).await;
    w.roles.answer(1, refused(H1));
    w.roles
        .answer(2, failed(json!({"owed_end":paid(H1, false)})));
    w.roles.hold(2);
    w.assign("owing").await;
    let doc = w.until(DOC, |d| d["turn"].get("owed").is_some()).await;
    let end = &doc["turns"][0];
    assert_eq!(end["body"]["forge_has"], false);
    assert_eq!(end["body"]["owed_host"], PLAYED_HOST);
    // The owing end states the head committed for it (turn.v2 `end_head`).
    assert_eq!(end["body"]["end_head"], H1);
    assert_eq!(
        end["owed"],
        json!({"host":PLAYED_HOST,"refusal":"hook declined","committed":H1})
    );
    // Another worker of the task waits for the tree. Once it has the note,
    // a bind that names this host, which this loop alone answers, and a beat
    // are scheduling steps. Either bridge may take a run request.
    let review = w
        .note("review", "look", "note.review", json!({"text":"look"}))
        .await;
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.note")
                .iter()
                .any(|e| e.body["note"] == "look" && e.body["state"] == "taken")
        })
        .await;
    w.bind("review", 1).await;
    w.beats(1).await;
    // The owing host keeps the worker: a bind elsewhere is not done.
    let reply = w.ask(there("impl", 2)).await;
    assert_ne!(reply["state"], "done", "{reply}");
    // The run alone is still the turn held here, and the reviewer has none.
    assert_eq!(w.h.doc(DOC).await["turn"]["id"], doc["turn"]["id"]);
    let reviewer = w.h.doc("doc.bridge.seat.worker.review.demo.12").await;
    assert!(reviewer.get("turn").is_none(), "{reviewer:#}");
    w.end_turn(&doc["turn"]["id"]).await;
    let doc = w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    // Counted once the run alone is over: the script has written each input,
    // and the reviewer's is not among them.
    assert_eq!(w.roles.runs().len(), 2);
    // A run alone that commits again would break the owing end's link at
    // the reader (review 12311 item 9, on #2489): this one commits nothing.
    assert_eq!(doc["turns"][0]["owed"]["committed"], H1);
    assert_eq!(doc["turns"][0]["owed"]["refusal"], "hook declined again");
    assert!(doc["turns"][0]["owed"].get("done").is_none());
    let request = &w.roles.runs()[1];
    assert!(request.get("notes").is_none());
    assert_eq!(request["owed"]["turn"], end["id"]);
    assert_eq!(request["owed"]["refusal"], "hook declined");
    let alone = &doc["turns"][1]["body"];
    assert_eq!(alone["notes"], json!([]));
    assert_eq!(alone["family"], Value::Null);
    assert_eq!(alone["can_write"], false);
    assert_eq!(alone["from_turn"], end["id"]);
    for key in ["model", "account", "runtime", "owed_host"] {
        assert!(alone.get(key).is_none(), "{key}");
    }
    // Refused, it is stated by nobody, holds the tree and the host.
    assert!(w.turns("round-end-done").is_empty());
    let reply = w.ask(there("impl", 2)).await;
    let why = reply["reason"].as_str().unwrap();
    assert!(why.contains(PLAYED_HOST), "{why}");
    assert_eq!(w.roles.runs().len(), 2);

    // The next note's turn runs it first. Then the reviewer has the tree.
    let mut both = wrote(H3);
    both["owed_end"] = paid(H1, true);
    w.roles.answer(3, both);
    w.roles.answers(quiet());
    let next = w.assign("next").await;
    w.h.ack(&next).await;
    w.h.ack(&review).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 4);
    assert_eq!(runs[2]["owed"]["refusal"], "hook declined again");
    assert_eq!(runs[3]["seat"], json!(worker("review")));
    let done = w.turns("round-end-done");
    assert_eq!(done.len(), 1);
    let body = &done[0].body;
    assert_eq!(body["id"], end["body"]["id"]);
    assert_eq!(body["from_turn"], end["id"]);
    assert_eq!(body["end_head"], H1);
    assert_eq!(body["family"], "gpt");
    let doc = w.h.doc(DOC).await;
    let owed = &doc["turns"][0]["owed"];
    assert_eq!(owed["done"]["id"], done[0].env.id);
    assert_eq!(owed["done"]["body"], *body);
    assert_eq!(owed["done"]["published"], true);
    let reply = w.ask(there("impl", 2)).await;
    assert_eq!(reply["state"], "done", "{reply}");
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// A debt refused before its commit has no checkpoint; the first real one,
/// though its push is refused, is pinned, and done and the successor are at
/// it (review 12329 item 10).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_uncommitted_debt_is_paid_at_its_first_real_checkpoint() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    // Refused before the commit: the round end names the prior link.
    w.roles.answer(
        1,
        failed(json!({"round_end":{"head":"START_HEAD","pushed":false,
            "refusal":"hook declined","commits":[]},
            "run":{"session":"model-a-[impl-demo#12]","result_ok":true}})),
    );
    // The run alone commits H2, and its push is refused too.
    w.roles
        .answer(2, failed(json!({"owed_end":paid(H2, false)})));
    w.roles.hold(2);
    w.assign("owing").await;
    let doc = w.until(DOC, |d| d["turn"].get("owed").is_some()).await;
    let end = doc["turns"][0].clone();
    assert_eq!(end["body"]["forge_has"], false);
    assert!(end["body"].get("end_head").is_none(), "{end:#}");
    assert!(end["owed"].get("committed").is_none(), "{end:#}");
    w.end_turn(&doc["turn"]["id"]).await;
    let doc = w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    assert_eq!(doc["turns"][0]["owed"]["committed"], H2);
    assert!(doc["turns"][0]["owed"].get("done").is_none());
    // The next turn pays it at H2 and starts there.
    let mut both = wrote(H3);
    both["owed_end"] = paid(H2, true);
    w.roles.answer(3, both);
    let next = w.assign("next").await;
    w.h.ack(&next).await;
    let done = w.turns("round-end-done");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].body["from_turn"], end["id"]);
    assert_eq!(done[0].body["end_head"], H2);
    let ended = w.turns("ended");
    let last = ended.last().unwrap();
    assert_eq!(last.body["start_head"], H2, "{:#}", last.body);
    assert_eq!(last.body["end_head"], H3);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_runs_the_cut_turns_round_end_before_it_states_the_failure() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    let place = w.assign("cut").await;
    let doc = w.until(DOC, |d| d.get("turn").is_some()).await;
    let cut = doc["turn"].clone();
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    running.stop().await.unwrap();
    // The script counts a run once it has the request. Either way the next
    // run is the round end alone, and it waits for a word.
    for run in [1, 2] {
        w.roles.answer(
            run,
            json!({"outcome":"clean","messages":[],"owed_end":paid(H1, true)}),
        );
        w.roles.hold(run);
    }
    let running = w.start().await;
    let doc = w.until(DOC, |d| d["turn"].get("first").is_some()).await;
    assert_eq!(doc["turn"]["id"], cut["id"]);
    // While it runs, held, the cut turn is not reported failed, and its
    // note, delivered again, is kept until it is.
    w.bind("review", 1).await;
    w.beats(1).await;
    assert!(w.turns("failed").is_empty());
    assert_eq!(w.turns("started").len(), 1);
    assert!(!w.h.p.hub.events(&place).contains(&Ev::Ack));
    w.end_turn(&cut["id"]).await;
    let doc = w
        .until(DOC, |d| {
            d["turns"][1]["published"] == true && d["turns"][0]["owed"]["done"]["published"] == true
        })
        .await;
    w.h.ack(&place).await;
    let failed = &doc["turns"][0]["body"];
    assert_eq!(failed["ending"]["kind"], "restart");
    assert_eq!(failed["notes"][0]["id"], "cut");
    assert_eq!(failed["family"], "gpt");
    assert_eq!(failed["forge_has"], false);
    assert_eq!(failed["owed_host"], PLAYED_HOST);
    assert!(failed.get("end_head").is_none());
    let alone = &doc["turns"][1]["body"];
    assert_eq!(alone["from_turn"], cut["end_id"]);
    assert_eq!(alone["notes"], json!([]));
    assert_eq!(alone["can_write"], false);
    let runs = w.roles.runs();
    assert_eq!(runs.last().unwrap()["owed"]["turn"], cut["end_id"]);
    assert!(runs.last().unwrap().get("notes").is_none());
    // The order on the hub: the start, the failure, the round end, the run.
    let order: Vec<_> =
        w.h.events("evt.bridge.turn")
            .iter()
            .map(|t| (t.body["phase"].clone(), t.body["id"].clone()))
            .collect();
    assert_eq!(
        order,
        [
            (json!("started"), cut["id"].clone()),
            (json!("failed"), cut["id"].clone()),
            (json!("round-end-done"), cut["id"].clone()),
            (json!("ended"), alone["id"].clone()),
        ]
    );
    assert_eq!(doc["turns"][0]["owed"]["done"]["body"]["end_head"], H1);
    running.stop().await.unwrap();
    // Another restart states nothing again.
    let mut running = w.start().await;
    w.h.check_loop(&mut running).await;
    assert_eq!(w.h.events("evt.bridge.turn").len(), 4);
    running.stop().await.unwrap();
    w.check();
}

/// `hgl-ai tree free`, played: these answers, and then each tree is freed. What it is
/// asked comes by the channel.
fn frees(
    first: Vec<(i32, Value)>,
) -> (
    hgl_ai_bridge::PlayedTree,
    tokio::sync::watch::Receiver<Vec<Value>>,
) {
    let (asked, asks) = tokio::sync::watch::channel(Vec::<Value>::new());
    let tree: hgl_ai_bridge::PlayedTree = std::sync::Arc::new(move |words| {
        let request = freeing(words);
        let key = request["key"].clone();
        let at = asked.borrow().len();
        asked.send_modify(|all| all.push(request));
        let freed = (0, json!({"key":key,"freed":true}));
        first.get(at).cloned().unwrap_or(freed)
    });
    (tree, asks)
}

/// The turn that a stop cut short still has the tree, and its round end runs under
/// another id: that waits until tree has freed it (hgl-ai#5032).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_frees_the_cut_turns_tree_before_its_round_end_runs() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    w.assign("cut").await;
    let doc = w.until(DOC, |d| d.get("turn").is_some()).await;
    let cut = doc["turn"]["id"].clone();
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    running.stop().await.unwrap();

    // A command of tree is at the place when it is first asked, and the next one fails.
    let (tree, mut asks) = frees(vec![
        (
            1,
            json!({"error":"another command holds the place lock","code":"in-use"}),
        ),
        (1, json!({"error":"no space","code":"tree"})),
    ]);
    w.h.opts.played_tree = Some(tree);
    std::fs::remove_file(w.roles.0.join("hold.1")).unwrap();
    for run in [1, 2] {
        w.roles.answer(run, alone(H1));
    }
    let running = w.start().await;
    asks.wait_for(|all| all.len() == 1).await.unwrap();
    // The loop goes on meanwhile, and nothing starts in the tree.
    w.bind("review", 1).await;
    assert!(w.h.doc(DOC).await["turn"].get("first").is_none());
    w.beats(1).await;
    asks.wait_for(|all| all.len() == 2).await.unwrap();
    w.bind("review", 1).await;
    assert!(w.h.doc(DOC).await["turn"].get("first").is_none());
    w.beats(1).await;
    asks.wait_for(|all| all.len() == 3).await.unwrap();
    w.until(DOC, |d| d["turns"][0]["owed"]["done"]["published"] == true)
        .await;
    let user = json!({"kind":"turn","seat":worker("impl"),"turn":cut});
    let request = json!({"key":format!("{PLAYED_HOST}=demo=12"),"user":user});
    assert_eq!(*asks.borrow(), vec![request; 3]);
    running.stop().await.unwrap();
    w.check();
}

/// The document has the turn no more, and owes its round end. No listing came: this
/// bridge has no host file (hgl-ai#5032).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_frees_the_tree_of_an_owed_round_end_before_the_next_turn() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.answer(1, refused(H1));
    let place = w.assign("owes").await;
    let doc = w
        .until(DOC, |d| {
            d.get("turn").is_none() && d["turns"][0]["published"] == true
        })
        .await;
    assert!(doc["turns"][0]["owed"].is_object());
    w.h.ack(&place).await;
    running.stop().await.unwrap();

    let busy = json!({"error":"another command holds the place lock","code":"in-use"});
    let (tree, mut asks) = frees(vec![(1, busy)]);
    w.h.opts.played_tree = Some(tree);
    w.roles.hold(2);
    let running = w.start().await;
    asks.wait_for(|all| all.len() == 1).await.unwrap();
    assert_eq!(
        asks.borrow()[0]["user"]["turn"],
        doc["turns"][0]["body"]["id"]
    );
    w.assign("more").await;
    w.bind("review", 1).await;
    assert!(w.h.doc(DOC).await.get("turn").is_none());
    w.beats(1).await;
    asks.wait_for(|all| all.len() == 2).await.unwrap();
    w.until(DOC, |d| d.get("turn").is_some()).await;
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bind_over_a_silent_host_displaces_its_turn_once() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    w.assign("lost").await;
    let doc = w.until(DOC, |d| d.get("turn").is_some()).await;
    let turn = doc["turn"].clone();
    let mut over = here("impl", 2);
    over["over"] = json!(true);
    // The bridge that runs the turn answers, so its own turn is not written over.
    assert_eq!(w.ask(over).await["state"], "refused");
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    running.stop().await.unwrap();

    let (second, theirs) = w.second().await;
    assert_eq!(w.ask(there("impl", 2)).await["state"], "refused");
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["bindings"][1]["over"], turn["id"]);
    assert_eq!(doc["bindings"][0]["void"], true);
    let displaced = w.turns("ended");
    assert_eq!(displaced.len(), 1);
    assert_eq!(displaced[0].body["outcome"], "displaced");
    assert_eq!(displaced[0].env.id, turn["end_id"]);
    assert_eq!(displaced[0].env.sender, "bridge.second");
    assert_eq!(displaced[0].body["host"], PLAYED_HOST);

    // The silent bridge comes back. It states no end, and forgets its copy.
    let running = w.start().await;
    w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
    let next = w.assign("next").await;
    w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    assert!(!w.h.p.hub.events(&next).is_empty());
    assert_eq!(theirs.runs().len(), 1);
    assert_eq!(w.turns("ended").len(), 2);
    assert!(w.turns("failed").is_empty());
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_worker_is_cleared_after_its_landed_turn() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    assert_eq!(w.h.doc(HANDOFF).await["role"]["head"], H1);
    let mut last = quiet();
    last["messages"] = json!([{"kind":"note.distil","to":{"kind":"control","name":"desk"},
        "body":{"layer":"project","repo":"demo",
            "lines":[{"line":"Drain once.","rests_on":"demo#12"}]}}]);
    w.roles.answers(last);
    w.roles.desk_answers(quiet());
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    let doc = w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    w.h.ack(&landed).await;
    assert_eq!(doc["cleared"], true);
    assert_eq!(doc["ended"]["seq"], landed.seq);
    assert_eq!(doc["bindings"][0]["released"], true);
    let last = &doc["turns"][1]["body"];
    assert_eq!(last["family"], Value::Null);
    assert_eq!(last["can_write"], false);
    assert_eq!(last["outcome"], "clean");
    assert_eq!(w.adaptor.runs().len(), 1);
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    assert!(hub.doc_get(HANDOFF).await.unwrap().is_none());
    let cleared = w.seats("cleared");
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0]["pending"], json!([]));
    assert_eq!(w.seats("released").len(), 1);

    // The lines of its record went on to the control seat, naming no task.
    let distil =
        w.h.p
            .hub
            .stored()
            .into_iter()
            .filter_map(|s| s.decode().ok())
            .find(|m| m.env.kind == "note.distil")
            .unwrap();
    assert_eq!(distil.env.from_seat(), Some(worker("impl")));
    assert_eq!(distil.env.role.as_deref(), Some("implementor"));
    assert_eq!(distil.env.account.as_deref(), Some("login"));
    assert_eq!(distil.env.about.as_ref().and_then(|a| a.issue), None);
    w.h.ack(&distil.place).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 3);
    assert!(runs[2].get("topic").is_none());

    let late = w.assign("late").await;
    w.h.ack(&late).await;
    let end = &w.h.doc("doc.bridge.note.late").await["end"];
    assert_eq!(end["kind"], "drop");
    let at = end["cleared"]["revision"].as_u64().unwrap();
    let marked = hub
        .doc_get_at(DOC, kit::Revision(at))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(marked.value["cleared"], true);
    let dropped = w.h.events("evt.bridge.note").pop().unwrap();
    assert_eq!(dropped.body["note"], "late");
    assert_eq!(dropped.body["end"], "drop");
    assert_eq!(dropped.body["kind"], "note.assign");
    let reply = w.ask(here("impl", 2)).await;
    assert_eq!(reply["state"], "refused");
    assert_eq!(w.roles.runs().len(), 3);
    running.stop().await.unwrap();

    // A restarted bridge drops the later notes too.
    let running = w.start().await;
    let later = w.assign("later").await;
    w.h.ack(&later).await;
    assert_eq!(w.roles.runs().len(), 3);
    assert_eq!(w.seats("cleared").len(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The place in EVT at which the task's issue was opened again.
const LIFE: u64 = 118204;

/// The bind that starts the worker's next life.
fn again(mut body: Value) -> Value {
    body["again"] = json!(true);
    body["life"] = json!(LIFE);
    body
}

impl W {
    /// The implementor's first life: one turn under `bind`, then the closure
    /// `id` of its task, and its clearing.
    async fn live_and_clear(&self, bind: Value, id: &str) -> Value {
        assert_eq!(self.ask(bind).await["state"], "done");
        self.h.ack(&self.assign(&format!("{id}-work")).await).await;
        self.roles.answers(quiet());
        let closed = json!({"text":"Closed"});
        let place = self.note("impl", id, "note.closed", closed).await;
        let doc = self.until(DOC, |d| d.get("cleared_by").is_some()).await;
        self.h.ack(&place).await;
        doc
    }
}

/// The issue is closed and opened again (hgl-ai#3785). `restart`: the bridge
/// stops between the bind's write and the first turn under it.
async fn opened_again(restart: bool) {
    let mut w = W::new().await;
    let mut running = w.start().await;
    w.live_and_clear(here("impl", 1), "closed").await;
    w.beats(11).await;
    let old = w.until(DOC, |d| d["cleared_by"]["drained"] == true).await;
    // A bind of the old life that comes late.
    let late = w.ask(here("impl", 2)).await;
    assert_eq!(late["state"], "refused");
    assert_eq!(late["reason"], "the worker's task is over");
    let writes = |w: &W| w.h.p.hub.writes().iter().filter(|x| x.name == DOC).count();
    let before = writes(&w);
    for _ in 0..2 {
        let reply = w.ask(again(here("impl", 2))).await;
        assert_eq!(reply["state"], "done", "{reply}");
    }
    assert_eq!(writes(&w), before + 1);
    let doc = w.h.doc(DOC).await;
    for key in ["cleared", "cleared_by", "ended", "closing", "handoff"] {
        assert!(doc.get(key).is_none(), "{key}");
    }
    assert_eq!(doc["turns"], old["turns"]);
    assert_eq!(doc["bindings"][0], old["bindings"][0]);
    if restart {
        running.stop().await.unwrap();
        running = w.start().await;
    }

    w.roles.answers(wrote(H2));
    let first = w.assign("again").await;
    w.h.ack(&first).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 3);
    let request = &runs[2];
    assert_eq!(request["binding"]["number"], 2);
    assert_eq!(request["binding"]["level"], "task-only");
    // Tree makes the task's place again only for its new life.
    assert_eq!(request["life"], LIFE);
    assert!(runs[..2].iter().all(|r| r.get("life").is_none()));
    assert!(request["thread"].is_object());
    assert!(request["binding"].get("session").is_none());
    for key in ["handoff", "history", "owed"] {
        assert!(request.get(key).is_none(), "{key}");
    }
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["turns"].as_array().unwrap().len(), 3);
    assert_eq!(doc["turns"][2]["body"]["binding"], 2);
    // Each life states its binding and its clearing, once.
    let doc = w
        .live_and_clear(again(here("impl", 2)), "closed-again")
        .await;
    assert_eq!(doc["bindings"][1]["released"], true);
    assert_eq!(doc["bindings"][1]["life"], LIFE);
    // The closing turn takes the place too.
    assert_eq!(w.roles.runs().last().unwrap()["life"], LIFE);
    let numbers = |state: &str| -> Vec<_> {
        let of = |s: Value| s["binding"]["number"].clone();
        w.seats(state).into_iter().map(of).collect()
    };
    assert_eq!(numbers("bound"), [1, 2]);
    assert_eq!(numbers("released"), [1, 2]);
    assert_eq!(w.seats("cleared").len(), 2);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_cleared_worker_is_bound_again_when_its_issue_is_opened_again() {
    opened_again(false).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_before_the_first_turn_of_the_next_life_changes_nothing() {
    opened_again(true).await;
}

/// The issue is closed and opened again: a control seat's topic has a part in the
/// new life once the implementor is bound in it (hgl-ai#4612). `had`: it had a topic
/// in the first life, which was cleared.
async fn topic_opened_again(had: bool) {
    let mut w = W::new().await;
    let running = w.start().await;
    w.live_and_clear(here("impl", 1), "closed").await;
    let coordinator = w.h.p.connect("coordinator");
    let close = async |id: &str| {
        let note = Draft::new("note.closed", json!({"text":"Closed"}));
        let note = note.id(id).about(demo());
        let place = coordinator.send_note("desk", note).await.unwrap().place;
        w.h.ack(&place).await;
        w.until(TOPIC, |d| d.get("cleared_by").is_some()).await
    };
    let end = async |id: &str| {
        let note = w.h.doc(&format!("doc.bridge.note.{id}")).await;
        note["end"]["kind"].clone()
    };
    if had {
        w.h.ack(&w.h.send_task("open").await).await;
        assert!(w.roles.runs().last().unwrap().get("life").is_none());
        close("desk-closed").await;
        // Until the implementor is bound again, nothing says that the task goes on.
        w.h.ack(&w.h.send_task("early").await).await;
        assert_eq!(end("early").await, "drop");
    }
    let ran = w.roles.runs().len();
    let reply = w.ask(again(here("impl", 2))).await;
    assert_eq!(reply["state"], "done", "{reply}");

    let sign = Draft::new("note.signoff", json!({"text":"Sign-off asked."}));
    let of = kit::About {
        pr: Some(40),
        head: Some(H1.into()),
        ..demo()
    };
    let sign = coordinator
        .send_note("desk", sign.id("sign").about(of))
        .await;
    w.h.ack(&sign.unwrap().place).await;
    assert_eq!(end("sign").await, "turn");
    let number = if had { 2 } else { 1 };
    let runs = w.roles.runs();
    assert_eq!(runs.len(), ran + 1);
    let request = &runs[ran];
    assert_eq!(request["life"], LIFE);
    assert_eq!(request["binding"]["number"], number);
    assert_eq!(request["topic"]["seat"]["issue"], 12);
    assert!(request["thread"].is_object());
    for key in ["history", "owed"] {
        assert!(request.get(key).is_none(), "{key}");
    }
    let doc = w.h.doc(TOPIC).await;
    assert_eq!(doc["life"], LIFE);
    assert!(doc.get("cleared").is_none() && doc.get("ended").is_none());
    // The next note goes on in the same life.
    w.h.ack(&w.h.send_task("more").await).await;
    let runs = w.roles.runs();
    assert_eq!(runs[ran + 1]["life"], LIFE);
    assert_eq!(runs[ran + 1]["binding"]["number"], number);

    // Its closure ends that life too, and no later note of it opens another.
    close("desk-closed-again").await;
    w.h.ack(&w.h.send_task("late").await).await;
    assert_eq!(end("late").await, "drop");
    assert_eq!(w.roles.runs().len(), ran + 2);
    let cleared = w.seats("cleared");
    let topics = cleared.iter().filter(|s| s["seat"]["kind"] == "topic");
    assert_eq!(topics.count(), number);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_cleared_topic_is_opened_again_with_its_task() {
    topic_opened_again(true).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_first_topic_in_a_later_life_names_that_life() {
    topic_opened_again(false).await;
}

/// The next life can be on another host, while this one's inbox of the worker
/// is still open and its copy of a session is still to go.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn the_next_life_on_another_host_takes_its_note_and_the_old_copy_goes() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    w.h.ack(&w.assign("first").await).await;
    // The first host is down while the second has the worker and ends it.
    running.stop().await.unwrap();
    assert_eq!(w.ask(there("impl", 2)).await["state"], "done");
    theirs.answers(quiet());
    let closed = json!({"text":"Closed"});
    w.note("impl", "closed", "note.closed", closed).await;
    let doc = w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    assert!(doc["bindings"][0]["released"] != true);
    // Its next life is on the second host too, whose inbox is not drained.
    theirs.answers(wrote(H2));
    let reply = w.ask(again(there("impl", 3))).await;
    assert_eq!(reply["state"], "done", "{reply}");
    // Back, the first host forgets its copy of the old life.
    let running = w.start().await;
    w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
    let place = w.assign("again").await;
    w.until("doc.bridge.note.again", |d| d.get("end").is_some())
        .await;
    assert_eq!(
        w.h.doc("doc.bridge.note.again").await["end"]["kind"],
        "turn"
    );
    w.acked_by(&place, 1).await;
    assert_eq!(theirs.runs().last().unwrap()["binding"]["number"], 3);
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// The host that cleared the worker still has its inbox open, and gets the
/// next life's note too. It drops nothing that is another host's now.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn the_host_that_cleared_the_worker_drops_no_note_of_its_next_life() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    let doc = w.live_and_clear(here("impl", 1), "closed").await;
    assert!(doc["cleared_by"].get("drained").is_none());
    let reply = w.ask(again(there("impl", 2))).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let place = w.assign("again").await;
    w.acked_by(&place, 1).await;
    let end = w.h.doc("doc.bridge.note.again").await["end"].clone();
    assert_eq!(end["kind"], "turn", "{end}");
    assert_eq!(theirs.runs()[0]["binding"]["number"], 2);
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// A bridge that stopped before it stated its clearing states it with the
/// bind of the next life, which would else take the mark away unsaid.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_clearing_that_was_not_stated_is_stated_before_the_next_life() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.h.ack(&w.assign("first").await).await;
    running.stop().await.unwrap();
    w.amend(PLAYED_HOST, DOC, |d| {
        d["ended"] = json!({"seq":9,"ended_at":"20261218T000000Z"});
        d["cleared"] = json!(true);
        d.as_object_mut().unwrap().remove("handoff");
    })
    .await;
    // The other host is asked, and answers for itself.
    let (second, theirs) = w.second().await;
    assert!(w.seats("cleared").is_empty());
    assert_eq!(w.ask(again(there("impl", 2))).await["state"], "done");
    assert_eq!(w.seats("cleared").len(), 1);
    let doc = w.h.doc(DOC).await;
    assert!(doc.get("cleared").is_none() && doc.get("cleared_by").is_none());
    let place = w.assign("again").await;
    w.acked_by(&place, 1).await;
    assert_eq!(theirs.runs().len(), 1);
    second.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_clearing_names_the_copy_that_another_host_still_has() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    // The first host is down from here on.
    running.stop().await.unwrap();
    assert_eq!(w.ask(there("impl", 2)).await["state"], "done");
    theirs.answers(quiet());
    w.note("impl", "closed", "note.closed", json!({"text":"Closed"}))
        .await;
    w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    let cleared = w.seats("cleared");
    assert_eq!(
        cleared[0]["pending"],
        json!([{"number":1,"host":PLAYED_HOST}])
    );
    assert!(w.seats("released").iter().all(|r| r["host"] == "second"));
    // It forgets its copy when it is back, and says so.
    let running = w.start().await;
    w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
    assert!(
        w.seats("released")
            .iter()
            .any(|r| r["binding"] == json!({"number":1,"host":PLAYED_HOST}))
    );
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_workers_ask_carries_its_parts_and_its_answer_comes_back_to_it() {
    let mut w = W::new().await;
    let builder = w.h.p.connect(&w.h.p.identity("builder"));
    let mut requests = builder.requests("builder").await.unwrap();
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.bind("review", 1).await;
    let mut asks = wrote(H1);
    asks["messages"] = json!([{"kind":"req.builder.run","body":{"id":"20261219-085000-4c2a19",
        "repo":"demo","issue":12,"head":H1,"purpose":"ready","unit":"demo",
        "test":{"release":true}}}]);
    w.roles.answer(1, asks);
    w.assign("asks").await;
    let lost = w.h.next_delivery(&mut requests).await;
    let sent = lost.message.clone().unwrap();
    assert_eq!(sent.env.from_seat(), Some(worker("impl")));
    assert!(sent.env.seat.is_none() && sent.body.get("notify").is_none());
    assert_eq!(sent.env.role.as_deref(), Some("implementor"));
    assert_eq!(sent.env.account.as_deref(), Some("login"));
    assert_eq!(sent.env.model.as_deref(), Some("model-a"));
    let about = sent.env.about.clone().unwrap();
    assert_eq!(about.ask.as_deref(), Some(sent.env.id.as_str()));
    assert_eq!((about.repo, about.issue), (demo().repo, demo().issue));
    // The reply is lost with the bridge. It asks again as the same worker.
    lost.ack().await.unwrap();
    running.stop().await.unwrap();
    // The turn that the restart cut short owes its round end.
    let mut alone = quiet();
    alone["owed_end"] = paid(H1, true);
    w.roles.answer(2, alone);
    w.roles.answers(quiet());
    let running = w.start().await;
    let again = w.h.next_delivery(&mut requests).await;
    let m = again.message.as_ref().unwrap();
    assert_eq!(m.env.fixed(), sent.env.fixed());
    assert_eq!(m.body, sent.body);
    let reply = json!({"id":m.env.id,"state":"accepted","value":{"id":m.body["id"]}});
    builder.answer(m, reply).await.unwrap();
    again.ack().await.unwrap();
    let doc = w
        .until(DOC, |d| {
            d["asks"][0]["id"] == json!(sent.env.id) && d["asks"][0].get("request").is_none()
        })
        .await;
    assert_eq!(doc["asks"][0]["kind"], "build");

    // While it waits, nothing changes the tree: neither the round end of the
    // turn that the restart cut short nor another worker's turn (review 12329
    // item 7).
    let review = w
        .note("review", "look", "note.review", json!({"text":"look"}))
        .await;
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.note")
                .iter()
                .any(|e| e.body["note"] == "look" && e.body["state"] == "taken")
        })
        .await;
    w.beats(1).await;
    assert_eq!(w.roles.runs().len(), 1);
    let cut = w.h.doc(DOC).await["turn"].clone();
    assert!(cut.is_object());
    // Its answer releases the wait without a turn first. Then the round end
    // runs, then the answer's turn, then the reviewer's.
    let mut pass: Value = serde_json::from_slice(
        &std::fs::read(contracts().join("roles/note.test.v1.examples/ok/ready-pass.json")).unwrap(),
    )
    .unwrap();
    pass["body"]["head"] = json!(H1);
    tester_wrote(&w.h.p, &json!(worker("impl")), &sent.env.id, &pass["body"]).await;
    let tester = w.h.p.connect(&w.h.p.identity("tester"));
    let answer = Draft::new("note.test", pass["body"].clone())
        .id("answer")
        .about(kit::About {
            ask: Some(sent.env.id.clone()),
            head: Some(H1.into()),
            ..demo()
        });
    let place = tester
        .send_note_to(&worker("impl"), answer)
        .await
        .unwrap()
        .place;
    w.h.ack(&place).await;
    w.h.ack(&review).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 4, "{runs:#?}");
    assert!(runs[1].get("notes").is_none());
    assert_eq!(runs[1]["owed"]["turn"], cut["end_id"]);
    let first = |run: &Value| run["notes"][0]["note"]["env"]["id"].clone();
    assert_eq!(first(&runs[2]), "answer");
    assert_eq!(first(&runs[3]), "look");
    assert_eq!(w.h.doc(DOC).await["asks"], json!([]));
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn the_handoff_names_every_ask_that_the_seat_still_waits_on() {
    let mut w = W::new().await;
    let builder = w.h.p.connect(&w.h.p.identity("builder"));
    let mut requests = builder.requests("builder").await.unwrap();
    let running = w.start().await;
    w.bind("impl", 1).await;
    // Roles' record names none: the bridge completes it.
    let mut asks = wrote(H1);
    asks["messages"] = json!([{"kind":"req.builder.run","body":{"id":"20261219-085000-4c2a19",
        "repo":"demo","issue":12,"head":H1,"purpose":"ready","unit":"demo",
        "test":{"release":true}}}]);
    w.roles.answer(1, asks);
    w.assign("asks").await;
    let taken = w.h.next_delivery(&mut requests).await;
    let m = taken.message.as_ref().unwrap();
    let reply = json!({"id":m.env.id,"state":"accepted","value":{"id":m.body["id"]}});
    builder.answer(m, reply).await.unwrap();
    taken.ack().await.unwrap();
    let doc = w
        .until(DOC, |d| {
            d.get("turn").is_none() && d["asks"][0].get("request").is_none()
        })
        .await;
    assert_eq!(doc["asks"][0]["expected"], "release");
    let handoff = w.h.doc(HANDOFF).await;
    assert_eq!(handoff["role"]["asked"], json!([m.env.id]), "{handoff}");
    assert_eq!(handoff["role"]["head"], H1);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_handoff_that_named_a_build_names_the_ask_before_the_reply_runs() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.answer(1, wrote(H1));
    w.roles.answers(quiet());
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.until(DOC, |d| d.get("turn").is_none() && d["handoff"].is_object())
        .await;
    running.stop().await.unwrap();
    // As an older bridge left it: the list names the build.
    let build = "20261217-000000-aaaaaa";
    let row = json!({"kind":"build","id":"ask-a","ref":build,"head":H1,"purpose":"iterate",
        "task":{"repo":"demo","issue":12},"expected":"build"});
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let mut record = bridge.doc_get(HANDOFF).await.unwrap().unwrap();
    record.value["role"]["asked"] = json!([build]);
    let revision = bridge
        .doc_update(HANDOFF, record.value, record.revision)
        .await
        .unwrap();
    let mut seat = bridge.doc_get(DOC).await.unwrap().unwrap();
    seat.value["asks"] = json!([row]);
    seat.value["handoff"]["revision"] = json!(revision.0);
    bridge
        .doc_update(DOC, seat.value, seat.revision)
        .await
        .unwrap();
    let body = builder_wrote(&w.h.p, &json!(worker("impl")), "ask-a", &row, "pass").await;
    let running = w.start().await;
    let note = Draft::new("note.build", body)
        .id("built")
        .about(kit::About {
            ask: Some("ask-a".into()),
            ..demo()
        });
    let builder = w.h.p.connect(&w.h.p.identity("builder"));
    let place = builder
        .send_note_to(&worker("impl"), note)
        .await
        .unwrap()
        .place;
    w.h.ack(&place).await;
    let runs = w.roles.runs();
    let run = runs.last().unwrap();
    assert_eq!(run["notes"][0]["note"]["env"]["id"], "built");
    assert_eq!(run["notes"][0]["matched"]["id"], "ask-a");
    assert_eq!(run["handoff"]["record"]["role"]["asked"], json!(["ask-a"]));
    assert_eq!(run["handoff"]["revision"], revision.0);
    // The seat's document as the reply's turn started: it names the same record.
    let writes = w.h.p.hub.writes();
    let mut of = writes.iter().filter(|w| w.name == DOC);
    let start = of.find(|w| w.value["turn"]["claim"]["note"] == "built");
    assert_eq!(start.unwrap().value["handoff"]["revision"], revision.0);
    assert_eq!(run["handoff"]["record"]["role"]["head"], H1);
    assert_eq!(w.h.doc(DOC).await["asks"], json!([]));
    running.stop().await.unwrap();
    w.check();
}

/// The worker's reply turn is admitted and cut short, so it leaves no handoff:
/// the bridge is restarted, or another host's bind takes the turn.
async fn cut_after_a_reply(over: bool) {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.answer(1, wrote(H1));
    w.roles.answers(quiet());
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.until(DOC, |d| d.get("turn").is_none() && d["handoff"].is_object())
        .await;
    let row = json!({"kind":"build","id":"ask-a","ref":"20261217-000000-aaaaaa","head":H1,
        "purpose":"iterate","task":{"repo":"demo","issue":12},"expected":"build"});
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let mut record = bridge.doc_get(HANDOFF).await.unwrap().unwrap();
    record.value["role"]["asked"] = json!(["ask-a"]);
    let revision = bridge
        .doc_update(HANDOFF, record.value.clone(), record.revision)
        .await
        .unwrap();
    let mut seat = bridge.doc_get(DOC).await.unwrap().unwrap();
    seat.value["asks"] = json!([row]);
    seat.value["handoff"]["revision"] = json!(revision.0);
    bridge
        .doc_update(DOC, seat.value, seat.revision)
        .await
        .unwrap();
    let body = builder_wrote(&w.h.p, &json!(worker("impl")), "ask-a", &row, "pass").await;
    w.roles.hold(2);
    let note = Draft::new("note.build", body)
        .id("built")
        .about(kit::About {
            ask: Some("ask-a".into()),
            ..demo()
        });
    let builder = w.h.p.connect(&w.h.p.identity("builder"));
    builder.send_note_to(&worker("impl"), note).await.unwrap();
    w.until(DOC, |d| d["asks"] == json!([]) && d.get("turn").is_some())
        .await;
    running.stop().await.unwrap();
    std::fs::remove_file(w.roles.0.join("hold.2")).unwrap();
    let mut other = None;
    let running = if over {
        let (second, roles) = w.second().await;
        roles.answers(quiet());
        other = Some(roles);
        let mut over = there("impl", 2);
        over["over"] = json!(true);
        let reply = w.ask(over).await;
        assert_eq!(reply["state"], "done", "{reply}");
        second
    } else {
        w.start().await
    };
    let doc = w.until(DOC, |d| d.get("turn").is_none()).await;
    // Nothing is written there. The next turn is told that the ask is over.
    assert_eq!(doc["handoff"]["revision"], revision.0);
    let live = bridge.doc_get(HANDOFF).await.unwrap().unwrap();
    assert_eq!(live.revision, revision);
    let next = w.assign("next").await;
    w.h.ack(&next).await;
    let runs = other.as_ref().unwrap_or(&w.roles).runs();
    let run = runs.last().unwrap();
    assert_eq!(run["notes"][0]["note"]["env"]["id"], "next");
    let told = &run["handoff"]["record"];
    assert_eq!(told["role"]["asked"], json!([]), "{over} {told}");
    // The rest of the record stays.
    assert_eq!(told["role"]["head"], record.value["role"]["head"]);
    assert_eq!(told.get("model"), record.value.get("model"));
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn the_turn_after_a_reply_turn_cut_short_is_told_of_no_retired_ask() {
    cut_after_a_reply(false).await;
    cut_after_a_reply(true).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_control_seats_topic_has_its_own_session_and_ends_with_its_task() {
    let mut w = W::new().await;
    let talked = |session: &str| {
        json!({"outcome":"clean","messages":[],
            "run":{"session":session,"result_ok":true}})
    };
    w.roles.answers(layered(talked("model-a-[desk-demo#12]")));
    let running = w.start().await;
    for id in ["open", "again"] {
        let place = w.h.send_task(id).await;
        w.h.ack(&place).await;
    }
    w.roles.answers(quiet());
    let plain = w.h.send("plain").await;
    w.h.ack(&plain).await;
    let runs = w.roles.runs();
    let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    let desk = json!({"kind":"control","name":"desk"});
    assert_eq!(runs[0]["seat"], desk);
    assert_eq!(runs[0]["topic"], json!({"seat":topic}));
    assert_eq!(runs[0]["topics"], json!([topic]));
    assert_eq!(runs[0]["binding"]["number"], 1);
    assert_eq!(runs[0]["target"], json!({"kind":"inbox"}));
    assert!(runs[0]["thread"].is_object());
    assert_eq!(runs[1]["topic"]["session"], "model-a-[desk-demo#12]");
    assert!(runs[1].get("thread").is_none());
    assert!(runs[0].get("layers").is_none());
    assert_eq!(runs[1]["layers"], versions());
    // A note that names no task has no topic and no binding.
    assert!(runs[2].get("topic").is_none());
    assert!(runs[2].get("layers").is_none());
    assert!(runs[2]["binding"].get("number").is_none());

    let doc = w.h.doc(TOPIC).await;
    assert_eq!(doc["turns"].as_array().unwrap().len(), 2);
    let end = &doc["turns"][0]["body"];
    assert_eq!(end["seat"], topic);
    assert_eq!(end["role"], "designer");
    assert_eq!(end["binding"], 1);
    assert_eq!(end["can_write"], false);
    let binding = &doc["bindings"][0];
    assert_eq!(binding["proven"], true);
    assert!(binding["rules"]["revision"].as_u64().unwrap() > 0);
    assert!(binding.get("step").is_none());
    let own = w.h.record().await;
    assert_eq!(own["topics"], json!([topic]));
    assert_eq!(own["turns"].as_array().unwrap().len(), 1);

    // A designer does not distil, so the task's end starts no turn.
    let note = Draft::new("note.landed", json!({"text":"Landed"}))
        .id("landed")
        .about(demo());
    let hub = w.h.p.connect("coordinator");
    let landed = hub.send_note("desk", note).await.unwrap().place;
    w.h.ack(&landed).await;
    assert_eq!(w.roles.runs().len(), 3);
    let doc = w.h.doc(TOPIC).await;
    assert_eq!(doc["cleared"], true);
    assert_eq!(w.adaptor.runs().len(), 1);
    assert_eq!(
        w.h.doc("doc.bridge.note.landed").await["end"]["kind"],
        "drop"
    );
    assert_eq!(w.h.record().await["topics"], json!([]));
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_distilling_role_has_a_last_turn_and_a_moved_topic_a_new_binding() {
    let mut w = W::new().await;
    let mut config = worker_rules();
    config["context"] = json!({"distil":["designer"]});
    w.h.change(config.clone()).await;
    w.roles.answers(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-a-[desk-demo#12]","result_ok":true}}));
    let running = w.start().await;
    let place = w.h.send_task("open").await;
    w.h.ack(&place).await;
    // The seat's row moves it to the other host. The topic follows with its
    // next note, in a new session.
    config["seat"][0]["account"] = json!("other");
    config["seat"][0]["model"] = json!("model-b");
    w.h.change(config).await;
    w.until(SEAT, |d| d.get("serving").is_none()).await;
    let (second, theirs) = w.second().await;
    theirs.answers(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-b-[desk-demo#12]","result_ok":true}}));
    assert_eq!(
        w.h.doc(TOPIC).await["bindings"].as_array().unwrap().len(),
        1
    );
    w.h.send_task("moved").await;
    let doc = w
        .until(TOPIC, |d| d["bindings"][0]["released"] == true)
        .await;
    assert_eq!(doc["bindings"][1]["host"], "second");
    assert_eq!(doc["bindings"][1]["proven"], true);
    let runs = theirs.runs();
    assert_eq!(runs[0]["binding"]["number"], 2);
    assert!(runs[0]["topic"].get("session").is_none());
    assert_eq!(runs[0]["history"][0]["env"]["id"], "open");
    let note = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let hub = w.h.p.connect("coordinator");
    hub.send_note("desk", note).await.unwrap();
    let doc = w.until(TOPIC, |d| d.get("cleared_by").is_some()).await;
    assert_eq!(doc["turns"].as_array().unwrap().len(), 3);
    assert_eq!(theirs.runs().len(), 2);
    assert_eq!(
        w.h.doc("doc.bridge.note.closed").await["end"]["kind"],
        "turn"
    );
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// A bound worker's own test of a gate build, named by the worker's parts and
/// answered to its own inbox, after a restart (#3346).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_workers_own_test_of_a_gate_build_ends_its_wait() {
    let (run, build) = ("20261217-020000-000002", "20261217-000000-aaaaaa");
    let seat = json!(worker("impl"));
    for (explicit, status) in [
        (false, "pass"),
        (false, "fail"),
        (true, "pass"),
        (true, "fail"),
    ] {
        let case = format!("explicit: {explicit}, {status}");
        let mut w = W::new().await;
        w.roles.answers(quiet());
        let mut body = json!({"repo":"demo","id":run,"kind":"custom","build":build,
            "steps":["unit"]});
        let mut row = json!({"kind":"test","id":"ask-g","task":{"repo":"demo","issue":12},
            "ref":run,"of_build":build,"expected":"custom"});
        if explicit {
            body["purpose"] = json!("gate");
            row["purpose"] = json!("gate");
        }
        let mut sent = row.clone();
        sent["request"] = json!({"about":{"repo":"demo","issue":12,"ask":"ask-g"},"body":body});
        let mut note = direct_wrote(&w.h.p, &seat, &sent).await;
        replies::made_a_gate_build(&w.h, build).await;
        note["purpose"] = json!("gate");
        note["status"] = json!(status);
        if status == "fail" {
            note["steps"] = json!([{"name":"unit","status":"fail","exit":1}]);
            note["tests"] = json!({"passed":0,"failed":1,"skipped":0});
        }
        let doc = format!("doc.tester.run.{run}");
        replies::amend(&w.h, "tester", &doc, |record| {
            for key in ["purpose", "status", "steps", "tests"] {
                record[key] = note[key].clone();
            }
        })
        .await;
        let running = w.start().await;
        w.bind("impl", 1).await;
        running.stop().await.unwrap();
        w.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([row]))
            .await;
        w.start().await.stop().await.unwrap();
        let running = w.start().await;
        let about = serde_json::from_value(json!({"repo":"demo","issue":12,"ask":"ask-g"}));
        let answer = Draft::new("note.test", note)
            .id("tested")
            .about(about.unwrap());
        let tester = w.h.p.connect(&w.h.p.identity("tester"));
        let place = tester
            .send_note_to(&worker("impl"), answer)
            .await
            .unwrap()
            .place;
        w.h.ack(&place).await;
        assert_eq!(w.h.doc(DOC).await["asks"], json!([]), "{case}");
        running.stop().await.unwrap();
        w.check();
    }
}

/// What `roles` gives for a writer's turn that ran a model and asks for its
/// Ready build: its usage first, then the build (units/roles/src/turn.rs).
fn with_usage(head: &str) -> Value {
    let mut result = wrote(head);
    let usage = json!({"kind":"evt.roles.run","about":{"repo":"demo","issue":12},"body":{
        "kind":"provider_turn","runtime":"codex","account":"0123456789ab","host":PLAYED_HOST,
        "seat":worker("impl"),"task":{"repo":"demo","issue":12},"binding":1,"provider":"gpt",
        "family":"gpt","model":"model-a","at":"20261219T120000Z","input_tokens":10,
        "output_tokens":5}});
    let ready = json!({"kind":"req.builder.run","body":{"id":"20261219-085000-4c2a19",
        "repo":"demo","issue":12,"head":head,"purpose":"ready","unit":"demo",
        "test":{"release":true}},"about":{"repo":"demo","issue":12,"head":head}});
    result["messages"] = json!([usage, ready]);
    result
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_workers_usage_and_ready_build_go_out_as_roles_sends_them() {
    let mut w = W::new().await;
    let builder = w.h.p.connect(&w.h.p.identity("builder"));
    let mut requests = builder.requests("builder").await.unwrap();
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.answers(with_usage(H1));
    w.assign("work").await;
    let asked = w.h.next_delivery(&mut requests).await;
    let m = asked.message.clone().unwrap();
    let reply = json!({"id":m.env.id,"state":"accepted","value":{"id":m.body["id"]}});
    builder.answer(&m, reply).await.unwrap();
    asked.ack().await.unwrap();
    let doc = w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    let end = &doc["turns"][0]["body"];
    assert_eq!(end["outcome"], "clean");
    assert_eq!(end["phase"], "ended");
    let usage = w.h.events("evt.roles.run").pop().unwrap();
    assert_eq!(usage.body["binding"], 1);
    assert_eq!(usage.body["seat"], json!(worker("impl")));
    assert_eq!(usage.body["turn"], end["id"]);
    assert_eq!(usage.body["account"], "7a3c9e1b2d44");
    assert_eq!(usage.env.from_seat(), Some(worker("impl")));
    assert_eq!(m.body["purpose"], "ready");
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_takeover_between_the_two_writes_of_a_start_takes_the_turn_back() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    // The start is held after its write, before the note's.
    let note = w.h.p.hub.gate(&format!("wrote:{DOC}"));
    w.assign("raced").await;
    note.reached().await;
    let doc = w.h.doc(DOC).await;
    let lost = doc["turn"]["id"].clone();
    assert!(lost.is_string());
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let doc = w.h.doc(DOC).await;
    // The turn never ran: it is taken back, and nothing displaced it.
    assert_ne!(doc["turn"]["id"], lost);
    assert!(doc["bindings"][1].get("over").is_none());
    assert!(doc.get("turns").is_none_or(|t| t == &json!([])));
    note.open();
    let doc = w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    assert_eq!(doc["turns"].as_array().unwrap().len(), 1);
    assert_eq!(doc["turns"][0]["body"]["host"], "second");
    assert_eq!(doc["turns"][0]["body"]["notes"][0]["id"], "raced");
    assert!(w.roles.runs().is_empty());
    assert_eq!(theirs.runs().len(), 1);
    assert!(
        w.h.events("evt.bridge.turn")
            .iter()
            .all(|t| t.body["id"] != lost)
    );
    assert_eq!(
        w.h.doc("doc.bridge.note.raced").await["end"]["turn"],
        doc["turns"][0]["body"]["id"]
    );
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_writers_turn_starts_at_the_head_that_the_tree_is_at() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    // The pin updater writes the same branch, after the implementor.
    let pin = json!({"worker":worker("pin"),"number":1,"host":PLAYED_HOST,"step":"dec-pin"});
    assert_eq!(w.ask(pin).await["state"], "done");
    // As pin-worker.json: no record, a round end with no commits listed.
    w.roles.answers(json!({"outcome":"clean","messages":[],
        "round_end":{"head":H2,"branch":"task","pushed":true}}));
    let bump = w
        .note("pin", "bump", "note.pin", json!({"text":"bump"}))
        .await;
    w.h.ack(&bump).await;
    let pin = w.h.doc("doc.bridge.seat.worker.pin.demo.12").await;
    // A pin's public evidence: worker seat, pin-updater role, explicit null
    // family, no login in body or stamps (#2489 comment 105960).
    let pins: Vec<_> =
        w.h.events("evt.bridge.turn")
            .into_iter()
            .filter(|e| e.body["seat"]["role"] == "pin")
            .collect();
    assert_eq!(pins.len(), 2);
    for e in &pins {
        assert_eq!(e.body["role"], "pin-updater");
        assert!(
            e.body.get("family").is_some_and(Value::is_null),
            "{}",
            e.body
        );
        for key in ["account", "model", "runtime"] {
            assert!(e.body.get(key).is_none(), "{key}: {}", e.body);
        }
        assert!(e.env.account.is_none() && e.env.model.is_none());
        assert_eq!(e.body["start_head"], H1);
    }
    let end = &pin["turns"][0]["body"];
    assert_eq!(end["start_head"], H1);
    assert_eq!(end["end_head"], H2);
    // And the implementor's next turn starts after the pin updater's.
    let next = w.assign("next").await;
    w.h.ack(&next).await;
    let started = w.turns("started").pop().unwrap();
    assert_eq!(started.body["start_head"], H2);
    running.stop().await.unwrap();
    w.check();
}

/// The document shows a running turn, and neither its preparation nor a start
/// of it is anywhere: it ended before it did anything, and owes nothing.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_running_worker_with_no_start_ends_without_work_or_debt() {
    let mut w = W::new().await;
    let (turn, _) = running_worker(&w, false).await;
    let running = w.start().await;
    let doc = w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    let phases: Vec<_> = w.h.events("evt.bridge.turn");
    assert_eq!(phases.len(), 2);
    for (half, phase) in phases.iter().zip(["started", "failed"]) {
        assert_eq!(half.body["phase"], phase);
        assert_eq!(half.body["id"], turn["id"]);
        assert_eq!(half.body["can_write"], false);
        assert!(half.body["family"].is_null());
    }
    assert_eq!(phases[1].env.id, turn["end_id"].as_str().unwrap());
    assert!(doc["turns"][1].get("owed").is_none(), "{doc:#}");
    // The next note runs at once.
    let next = w.assign("next").await;
    w.h.ack(&next).await;
    assert_eq!(notes_of(&w.roles.runs()), [json!("next")]);
    running.stop().await.unwrap();
    w.check();
}

/// The contracts' running worker, bound to this host, with its note's end.
/// `retained`: a writing start of it is on the hub, which no private field of
/// the document shows (review 12311 item 3).
async fn running_worker(w: &W, retained: bool) -> (Value, Value) {
    let path = contracts().join("bridge/doc.bridge.seat.v2.examples/ok/worker-running.json");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    doc["bindings"][0]["host"] = json!(PLAYED_HOST);
    doc["bindings"][0]["account"] = json!("login");
    doc["bindings"][0]["model"] = json!("model-a");
    doc.as_object_mut().unwrap().remove("handoff");
    // No build is awaited: a wait would hold the recovery (review 12329 item 7).
    doc["asks"] = json!([]);
    let turn = doc["turn"].clone();
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    hub.doc_create(DOC, doc.clone()).await.unwrap();
    let note = format!("doc.bridge.note.{}", turn["notes"][0].as_str().unwrap());
    let end = json!({"kind":"turn","turn":turn["id"],"at":turn["started_at"]});
    let end = json!({"seat":worker("impl"),"note":turn["notes"][0],"end":end});
    hub.doc_create(&note, end).await.unwrap();
    if retained {
        retain(w, &turn, &doc["turns"][0]["body"]["end_head"]).await;
    }
    (turn, doc)
}

/// State a writing start of `turn` at `head`.
async fn retain(w: &W, turn: &Value, head: &Value) {
    let start = json!({"account":"login","binding":turn["binding"],"can_write":true,
        "family":"gpt","host":PLAYED_HOST,"id":turn["id"],"model":"model-a",
        "notes":[{"id":turn["notes"][0]}],"phase":"started","role":"implementor",
        "runtime":"codex","seat":worker("impl"),"start_head":head,
        "started_at":turn["started_at"],"target":{"issue":12,"kind":"tree","repo":"demo"},
        "task":{"issue":12,"repo":"demo"}});
    let id = turn["id"].as_str().unwrap();
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    let start = Draft::new("evt.bridge.turn", start).v(2).id(id);
    hub.publish(start).await.unwrap();
}

/// The published start is honoured without a private field: the writing it
/// states is the turn's, and its round end runs first.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_running_worker_whose_start_is_only_published_is_recovered_with_its_round_end_first() {
    let mut w = W::new().await;
    let (turn, before) = running_worker(&w, true).await;
    w.roles
        .answers(json!({"outcome":"clean","messages":[],"owed_end":paid(H1, true)}));
    let running = w.start().await;
    let doc = w
        .until(DOC, |d| {
            d["turns"][2]["published"] == true && d["turns"][1]["owed"]["done"]["published"] == true
        })
        .await;
    let phases: Vec<_> =
        w.h.events("evt.bridge.turn")
            .iter()
            .map(|t| t.body["phase"].clone())
            .collect();
    assert_eq!(phases, ["started", "failed", "round-end-done", "ended"]);
    let failed = &doc["turns"][1]["body"];
    assert_eq!(failed["ending"]["kind"], "restart");
    assert_eq!(failed["can_write"], true);
    assert_eq!(failed["start_head"], before["turns"][0]["body"]["end_head"]);
    assert_eq!(failed["owed_host"], PLAYED_HOST);
    assert_eq!(w.roles.runs()[0]["owed"]["turn"], turn["end_id"]);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bound_statement_that_fails_after_the_write_is_done_and_stated_later() {
    let mut w = W::new().await;
    // No control seat here, so the worker's statement is the next of its kind.
    let mut rules = worker_rules();
    rules["seat"] = json!([]);
    w.h.change(rules).await;
    let mut running = w.start().await;
    w.h.check_loop(&mut running).await;
    w.h.p.hub.cut("evt.bridge.seat", 0);
    let reply = w.ask(here("impl", 1)).await;
    assert_eq!(reply["state"], "done", "{reply}");
    assert!(w.seats("bound").is_empty());
    // Another bind before the retry: neither statement is lost.
    let reply = w.ask(here("impl", 2)).await;
    assert_eq!(reply["state"], "done", "{reply}");
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.seat")
                .iter()
                .filter(|e| e.body["state"] == "bound")
                .count()
                == 2
        })
        .await;
    let numbers: Vec<_> = w
        .seats("bound")
        .iter()
        .map(|b| b["binding"]["number"].clone())
        .collect();
    assert_eq!(numbers, [json!(1), json!(2)]);
    // The seat loop goes on.
    let place = w.assign("after").await;
    w.h.ack(&place).await;
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_first_review_starts_a_new_session_with_the_thread() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("review", 1).await;
    w.roles
        .answers(layered(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-a-[review-demo#12]","result_ok":true}})));
    let round = |round: u64| json!({"text":"look","review":{"round":round}});
    for (id, n) in [("one", 1), ("again", 1), ("two", 2)] {
        let place = w.note("review", id, "note.review", round(n)).await;
        w.h.ack(&place).await;
    }
    let runs = w.roles.runs();
    assert_eq!(runs[1]["binding"]["session"], "model-a-[review-demo#12]");
    // The binding has the versions of the session before. The retry's session is
    // new and starts from `main`; round two goes on with the session it has.
    assert!(runs[1].get("layers").is_none());
    assert_eq!(runs[2]["layers"], versions());
    // A retry of round one is given the thread and the notes before it, as
    // for a new session, which is what roles then prepares.
    assert!(runs[1]["thread"].is_object());
    assert_eq!(runs[1]["history"][0]["env"]["id"], "one");
    for start in w.turns("started") {
        assert_eq!(start.body["can_write"], false);
        assert_eq!(start.body["family"], "gpt");
        assert_eq!(start.body["start_head"], H0);
    }
    assert_eq!(w.roles.reply(2)["accepted"]["session"], "new");
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_hold_counts_a_bound_worker_held_and_stopped() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let mut rules = worker_rules();
    rules["dispatch_hold"] = json!({"holds":[{"id":7,"by":"operator","reason":"maintenance",
        "at":"20261219T120000Z","host":PLAYED_HOST,"restart":true}]});
    w.h.change(rules).await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.drain").is_empty())
        .await;
    let drain = &w.h.events("evt.bridge.drain")[0].body;
    assert_eq!(drain["outcome"], "stopped");
    assert!(
        drain["seats"]
            .as_array()
            .unwrap()
            .contains(&json!(worker("impl")))
    );
    let held = w.seats("held");
    assert!(held.iter().any(|s| s["seat"] == json!(worker("impl"))));
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_topic_waits_for_its_thread_before_its_first_turn() {
    let mut w = W::new().await;
    let running = w.start().await;
    let key = "doc.state.thread.demo.14";
    let read = w.h.p.hub.gate(&format!("get:{key}"));
    let about = kit::About {
        repo: Some("demo".into()),
        issue: Some(14),
        ..Default::default()
    };
    let note = Draft::new("note.assign", json!({"text":"private"}))
        .id("early")
        .about(about);
    let hub = w.h.p.connect("coordinator");
    let place = hub.send_note("desk", note).await.unwrap().place;
    // The topic is bound, but its thread is not there yet: no turn.
    read.reached().await;
    read.open();
    assert!(w.roles.runs().is_empty());
    assert!(!w.h.p.hub.events(&place).contains(&Ev::Ack));
    let state = w.h.p.connect(&w.h.p.identity("state"));
    state.doc_create(key, thread(14)).await.unwrap();
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.ack(&place).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["thread"]["text"]["issue"], 14);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_cleared_topic_that_no_mark_names_is_finished_after_a_restart() {
    let mut w = W::new().await;
    w.roles.answers(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-a-[desk-demo#12]","result_ok":true}}));
    let running = w.start().await;
    let place = w.h.send_task("open").await;
    w.h.ack(&place).await;
    let note = Draft::new("note.landed", json!({"text":"Landed"}))
        .id("landed")
        .about(demo());
    let coordinator = w.h.p.connect("coordinator");
    let landed = coordinator.send_note("desk", note).await.unwrap().place;
    w.h.ack(&landed).await;
    w.until(SEAT, |d| d["topics"] == json!([])).await;
    running.stop().await.unwrap();
    // As a bridge that stopped after the clearing's write, before its mark.
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let topic = bridge.doc_get(TOPIC).await.unwrap().unwrap();
    let mut unmarked = topic.value.clone();
    unmarked.as_object_mut().unwrap().remove("cleared_by");
    bridge
        .doc_update(TOPIC, unmarked, topic.revision)
        .await
        .unwrap();
    let seat = bridge.doc_get(SEAT).await.unwrap().unwrap();
    let mut listed = seat.value.clone();
    listed["topics"] = json!([{"kind":"topic","name":"desk","repo":"demo","issue":12}]);
    bridge
        .doc_update(SEAT, listed, seat.revision)
        .await
        .unwrap();

    let running = w.start().await;
    w.until(SEAT, |d| d["topics"] == json!([])).await;
    let doc = w.h.doc(TOPIC).await;
    assert!(doc["cleared_by"]["revision"].is_u64(), "{doc:#}");
    // A later note of the task is dropped, not kept waiting.
    let late = w.h.send_task("late").await;
    w.h.ack(&late).await;
    assert_eq!(w.h.doc("doc.bridge.note.late").await["end"]["kind"], "drop");
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_control_seat_states_a_decided_drop_on_redelivery_before_it_acks() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    let place = w.h.send_task("open").await;
    w.h.ack(&place).await;
    let note = Draft::new("note.landed", json!({"text":"Landed"}))
        .id("landed")
        .about(demo());
    let coordinator = w.h.p.connect("coordinator");
    let landed = coordinator.send_note("desk", note).await.unwrap().place;
    w.h.ack(&landed).await;
    let cleared = w.until(TOPIC, |d| d["cleared_by"].is_object()).await;
    // A bridge decided this note's drop and stopped before stating it.
    let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let decided = json!({"seat":topic,"note":"orphan","seq":99,
        "end":{"kind":"drop","cleared":cleared["cleared_by"],"at":"20261218T000000Z"}});
    bridge
        .doc_create("doc.bridge.note.orphan", decided)
        .await
        .unwrap();
    let orphan = w.h.send_task("orphan").await;
    w.h.ack(&orphan).await;
    let drops: Vec<_> =
        w.h.events("evt.bridge.note")
            .into_iter()
            .filter(|e| e.body["note"] == "orphan")
            .collect();
    assert_eq!(drops.len(), 1);
    assert_eq!(drops[0].body["end"], "drop");
    assert_eq!(drops[0].body["seat"], topic);
    assert_eq!(drops[0].body["reason"], "cleared");
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_topics_closure_with_no_turn_ends_the_topics_own_asks() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    let place = w.h.send_task("open").await;
    w.h.ack(&place).await;
    // The topic's turn left a question of its task open.
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let topic = bridge.doc_get(TOPIC).await.unwrap().unwrap();
    let mut asked = topic.value.clone();
    asked["asks"] = json!([{"id":"q-0123abcd","kind":"question","turn":"20261217T000000Z-gone",
        "task":{"repo":"demo","issue":12}}]);
    bridge
        .doc_update(TOPIC, asked, topic.revision)
        .await
        .unwrap();
    let note = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let coordinator = w.h.p.connect("coordinator");
    let closed = coordinator.send_note("desk", note).await.unwrap().place;
    w.h.ack(&closed).await;
    let doc = w.until(TOPIC, |d| d["cleared_by"].is_object()).await;
    assert!(doc["ended"].is_object(), "{doc:#}");
    assert!(doc.get("asks").is_none_or(|a| a == &json!([])), "{doc:#}");
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_quiet_cleared_worker_is_drained_and_its_late_notes_still_drop() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.roles.answers(quiet());
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    w.h.ack(&landed).await;
    // Before the drain the worker's inbox drops a note. The late inbox gives
    // it back for later, and does not end it.
    let early = w.assign("early").await;
    w.h.ack(&early).await;
    w.h.p
        .hub
        .until(|hub| hub.events(&early).iter().any(|e| matches!(e, Ev::Nak(_))))
        .await;
    assert!(!w.h.p.hub.events(&early).contains(&Ev::Term));
    // Ten quiet beats drain the worker.
    w.beats(11).await;
    let doc = w.until(DOC, |d| d["cleared_by"]["drained"] == true).await;
    assert_eq!(doc["cleared"], true);
    // Its inbox is closed: the bridge's late inbox drops the note.
    let late = w.assign("late").await;
    w.h.ack(&late).await;
    assert_eq!(w.h.doc("doc.bridge.note.late").await["end"]["kind"], "drop");
    running.stop().await.unwrap();
    // A restart does not open it again, and drops the next one the same way.
    let running = w.start().await;
    let later = w.assign("later").await;
    w.h.ack(&later).await;
    assert_eq!(
        w.h.doc("doc.bridge.note.later").await["end"]["kind"],
        "drop"
    );
    assert_eq!(w.roles.runs().len(), 2);
    // A note that a turn ended is not stated dropped, and each drop once,
    // though the late inbox read every note again after the restart.
    let mut drops: Vec<_> =
        w.h.events("evt.bridge.note")
            .into_iter()
            .filter(|e| e.body["end"] == "drop")
            .map(|e| e.body["note"].as_str().unwrap().to_owned())
            .collect();
    drops.sort();
    assert_eq!(drops, ["early", "late", "later"]);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_turn_displaced_under_its_live_bridge_stops_no_other_seat() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, _theirs) = w.second().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    w.assign("lost").await;
    w.until(DOC, |d| d["turn"]["start"].is_object()).await;
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    // Its bridge sees the move and ends the held run. It decides nothing,
    // and the copy here goes.
    let moved = w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
    assert_eq!(moved["bindings"][1]["host"], "second");
    assert_eq!(w.turns("ended").len(), 1);
    assert!(w.turns("failed").is_empty());
    // This bridge still serves its control seat.
    w.roles.answers(quiet());
    let plain = w.h.send("plain").await;
    w.h.ack(&plain).await;
    assert_eq!(w.roles.runs().len(), 2);
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_running_worker_with_no_start_is_displaced_by_a_remote_bind() {
    let mut w = W::new().await;
    let path = contracts().join("bridge/doc.bridge.seat.v2.examples/ok/worker-running.json");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    // Its host is gone. Only the turn's note end says that it ran.
    let last = doc["bindings"].as_array().unwrap().len() - 1;
    doc["bindings"][last]["host"] = json!("third");
    doc["bindings"][last]["account"] = json!("login");
    doc["bindings"][last]["model"] = json!("model-a");
    doc.as_object_mut().unwrap().remove("handoff");
    let number = doc["bindings"][last]["number"].as_u64().unwrap() + 1;
    let turn = doc["turn"].clone();
    assert!(turn.get("start").is_none());
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    hub.doc_create(DOC, doc).await.unwrap();
    let note = format!("doc.bridge.note.{}", turn["notes"][0].as_str().unwrap());
    hub.doc_create(
        &note,
        json!({"seat":worker("impl"),"note":turn["notes"][0],
        "end":{"kind":"turn","turn":turn["id"],"at":turn["started_at"]}}),
    )
    .await
    .unwrap();
    let (second, _theirs) = w.second().await;
    let mut over = there("impl", number);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let doc = w.h.doc(DOC).await;
    assert!(doc.get("turn").is_none());
    let end = doc["turns"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(end["id"], turn["end_id"]);
    assert_eq!(end["body"]["outcome"], "displaced");
    let start = &w.turns("started")[0].body;
    assert_eq!(start["id"], turn["id"]);
    // Nothing shows that it prepared: both halves say that it wrote nothing.
    for half in [start, &end["body"]] {
        assert_eq!(half["host"], "third");
        assert_eq!(half["can_write"], false);
        assert!(half["family"].is_null());
    }
    assert!(end.get("owed").is_none());
    second.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bind_after_the_note_is_written_settles_its_answers_and_nothing_runs() {
    bind_after_the_note_write(false).await;
}

/// The displacing end's first publication fails: the old host acknowledges
/// the note only once that end is out (review 12329 item 11).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bind_after_the_note_write_holds_the_note_until_its_end_is_out() {
    bind_after_the_note_write(true).await;
}

async fn bind_after_the_note_write(cut_end: bool) {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    // The worker waits on a build. Its answer is the note that races.
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let live = bridge.doc_get(DOC).await.unwrap().unwrap();
    let mut asked = live.value.clone();
    asked["asks"] = json!([{"id":"req-0104-7c1e","kind":"build",
        "turn":"20261217T000000Z-gone","task":{"repo":"demo","issue":12}}]);
    bridge.doc_update(DOC, asked, live.revision).await.unwrap();
    let start = w.h.p.hub.gate(&format!("put:{DOC}"));
    let about = kit::About {
        ask: Some("req-0104-7c1e".into()),
        ..demo()
    };
    let note = Draft::new(
        "note.build",
        w.build_of(&worker("impl"), "req-0104-7c1e").await,
    )
    .id("built")
    .about(about);
    let builder = w.h.p.connect("builder");
    let place = builder
        .send_note_to(&worker("impl"), note)
        .await
        .unwrap()
        .place;
    // Held before the start's write, then before the write that settles the
    // answer, after the note's end.
    start.reached().await;
    let settle = w.h.p.hub.gate(&format!("put:{DOC}"));
    start.open();
    settle.reached().await;
    let lost = w.h.doc(DOC).await["turn"].clone();
    assert_eq!(
        w.h.doc("doc.bridge.note.built").await["end"]["turn"],
        lost["id"]
    );
    if cut_end {
        // The bind states the lost turn's start, then fails on the end.
        w.h.p.hub.cut("evt.bridge.turn", 1);
    }
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    settle.open();
    if cut_end {
        // The old host has moved off, and the end is not out: the note waits.
        let moved = w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
        assert_ne!(moved["turns"][0]["published"], true);
        assert!(w.turns("ended").is_empty());
        assert!(!w.h.p.hub.events(&place).contains(&Ev::Ack));
        // At a beat the end goes out; then the note is acknowledged.
        w.beats(1).await;
    }
    w.acked_by(&place, 2).await;
    assert_eq!(w.turns("ended").len(), 1);
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["asks"], json!([]), "{doc:#}");
    assert_eq!(doc["turns"][0]["id"], lost["end_id"]);
    assert_eq!(doc["turns"][0]["body"]["outcome"], "displaced");
    assert!(w.roles.runs().is_empty());
    assert!(theirs.runs().is_empty());
    assert!(w.turns("failed").is_empty());
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_closure_waits_for_the_owed_round_end_and_then_closes_without_it() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.answer(1, refused(H1));
    w.roles
        .answer(2, failed(json!({"owed_end":paid(H1, false)})));
    w.assign("owing").await;
    w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    assert_eq!(w.roles.runs().len(), 2);
    // The closure does not run while the round end is owed.
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.note")
                .iter()
                .any(|e| e.body["note"] == "landed")
        })
        .await;
    w.beats(1).await;
    assert_eq!(w.roles.runs().len(), 2);
    assert!(w.h.doc(DOC).await.get("ended").is_none());
    // An hour on, the run alone is tried again. It pays, and the close runs.
    w.roles.answer(
        3,
        json!({"outcome":"clean","messages":[],"owed_end":paid(H1, true)}),
    );
    w.roles
        .answers(json!({"outcome":"clean","messages":[],"place_removed":true}));
    // 115 beats of 31 s are short of the hour since the attempt.
    w.beats(115).await;
    assert_eq!(w.roles.runs().len(), 2);
    w.beats(2).await;
    w.h.ack(&landed).await;
    let doc = w.until(DOC, |d| d["cleared"] == true).await;
    assert!(doc["turns"][0]["owed"]["done"].is_object());
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 4);
    assert!(runs[2].get("notes").is_none());
    assert_eq!(runs[3]["notes"][0]["note"]["env"]["id"], "landed");
    assert!(runs[3].get("owed").is_none());
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_busy_close_runs_again_and_the_task_ends_with_the_one_that_ran() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.roles.answer(
        2,
        json!({"outcome":"busy","why":"in-use","place_removed":false,"messages":[]}),
    );
    w.roles
        .answers(json!({"outcome":"clean","messages":[],"place_removed":true}));
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.h.ack(&landed).await;
    let doc = w.until(DOC, |d| d["closing"].is_object()).await;
    assert!(doc.get("ended").is_none());
    assert_eq!(doc["closing"]["note"], "landed");
    // The close's inputs are kept whole: the hub may let the note go.
    assert_eq!(doc["closing"]["message"]["env"]["id"], "landed");
    assert_eq!(doc["closing"]["message"]["body"]["text"], "Landed");
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    let doc = w.until(DOC, |d| d["cleared"] == true).await;
    assert_eq!(doc["ended"]["seq"], landed.seq);
    assert!(doc.get("closing").is_none());
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[2]["notes"], runs[1]["notes"]);
    // The run again admits no note of its own, in either half.
    let again = &doc["turns"][2]["body"];
    assert_eq!(again["notes"], json!([]));
    let start = w.turns("started").pop().unwrap().body;
    assert_eq!((&start["id"], &start["notes"]), (&again["id"], &json!([])));
    assert_eq!(
        w.h.doc("doc.bridge.note.landed").await["end"]["turn"],
        doc["turns"][1]["body"]["id"]
    );
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_topic_closure_checks_again_for_a_send_marked_before_its_write() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    let place = w.h.send_task("open").await;
    w.h.ack(&place).await;
    let turn = w.h.doc(TOPIC).await["turns"][0]["body"]["id"].clone();
    // The closing write is held after its check.
    let close = w.h.p.hub.gate(&format!("put:{TOPIC}"));
    let note = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let coordinator = w.h.p.connect("coordinator");
    let closed = coordinator.send_note("desk", note).await.unwrap().place;
    close.reached().await;
    // Meanwhile a replay marks the topic's question for publication.
    let example = contracts().join("roles/evt.roles.question.v1.examples/ok/ask.json");
    let example: Value = serde_json::from_slice(&std::fs::read(example).unwrap()).unwrap();
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let live = bridge.doc_get(TOPIC).await.unwrap().unwrap();
    let mut marked = live.value.clone();
    let about = json!({"ask":"q-0123abcd","repo":"demo","issue":12});
    marked["asks"] = json!([{"id":"q-0123abcd","kind":"question","turn":turn,
        "task":{"repo":"demo","issue":12},"event_id":"ev-0123abcd","operation":"send"}]);
    marked["events"] = json!([{"id":"ev-0123abcd","kind":"evt.roles.question","v":1,
        "turn":turn,"sender":format!("bridge.{}", w.h.opts.host),"role":"designer",
        "about":about,"body":example["body"],"publishing":true}]);
    bridge
        .doc_update(TOPIC, marked, live.revision)
        .await
        .unwrap();
    close.open();
    // The closure waits. The replay at the next beat sends it, then the
    // topic ends: the send is not retired.
    w.beats(1).await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.roles.question").is_empty())
        .await;
    w.beats(1).await;
    let doc = w.until(TOPIC, |d| d["ended"].is_object()).await;
    w.h.ack(&closed).await;
    assert!(
        w.h.events("evt.roles.question")
            .iter()
            .any(|e| e.env.id == "ev-0123abcd"),
        "{doc:#}"
    );
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_writer_whose_document_cannot_be_taken_keeps_its_tree() {
    let mut w = W::new().await;
    // The implementor's document cannot be taken: it names another seat.
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let mut wrong = json!({"seat":{"kind":"worker","role":"impl","repo":"demo","issue":13},
        "repo":"demo","issue":12,"bindings":[{"number":1,"host":PLAYED_HOST,
        "account":"login","model":"model-a","step":"dec-impl-1","request":"r"}]});
    let made = bridge.doc_create(DOC, wrong.clone()).await.unwrap();
    let running = w.start().await;
    w.bind("review", 1).await;
    w.roles.answers(quiet());
    let review = w
        .note("review", "look", "note.review", json!({"text":"look"}))
        .await;
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.note")
                .iter()
                .any(|e| e.body["note"] == "look")
        })
        .await;
    w.beats(1).await;
    assert!(w.roles.runs().is_empty());
    // Once it is read, the tree is free and the reviewer runs.
    wrong["seat"]["issue"] = json!(12);
    bridge.doc_update(DOC, wrong, made).await.unwrap();
    w.beats(1).await;
    w.h.ack(&review).await;
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_rebind_during_a_wait_cancellation_fails_that_request_alone() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let live = bridge.doc_get(DOC).await.unwrap().unwrap();
    let mut asked = live.value.clone();
    asked["asks"] = json!([{"id":"old","kind":"build","turn":"20261217T000000Z-gone",
        "task":{"repo":"demo","issue":12}}]);
    bridge.doc_update(DOC, asked, live.revision).await.unwrap();
    // The cancellation's write is held. The seat moves meanwhile.
    let save = w.h.p.hub.gate(&format!("put:{DOC}"));
    let body = json!({"wait":{"seat":worker("impl"),"task":{"repo":"demo","issue":12},
        "ask":"old"},"decision":{"action":"end"},"reason":"cancel"});
    let id = w.h.p.ask("bridge", "run", body).unwrap();
    save.reached().await;
    // The other host starts once this one holds the request: either bridge
    // may take a run request, and only this one answers it here.
    let (second, _theirs) = w.second().await;
    let reply = w.ask(there("impl", 2)).await;
    assert_eq!(reply["state"], "done", "{reply}");
    save.open();
    w.h.p
        .hub
        .until(|hub| !hub.replies().is_empty() && w.h.p.reply(&id).is_some())
        .await;
    assert_eq!(w.h.p.reply(&id).unwrap().body["state"], "refused");
    // The bridge goes on serving its other seats.
    w.roles.answers(quiet());
    let plain = w.h.send("plain").await;
    w.h.ack(&plain).await;
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// Each statement costs every reader of it (hgl-ai#4679).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_worker_states_a_change_at_once_and_repeats_it_only_after_its_beats() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let said = |w: &W, state: &str| {
        let mut seats = w.seats(state);
        seats.retain(|b| b["seat"] == json!(worker("impl")));
        seats.len()
    };
    w.beats(15).await;
    assert_eq!(said(&w, "idle"), 1);
    w.beats(10).await;
    assert_eq!(said(&w, "idle"), 2);
    // A hold is stated with no beat, and its own beats count from there.
    let held = |hub: &MemoryHub| {
        messages(hub, "evt.bridge.seat")
            .iter()
            .any(|e| e.body["state"] == "held" && e.body["seat"] == json!(worker("impl")))
    };
    let mut rules = worker_rules();
    rules["dispatch_hold"] = json!({"holds":[{"id":7,"by":"operator","reason":"maintenance",
        "at":"20261219T120000Z","host":PLAYED_HOST}]});
    w.h.change(rules).await;
    w.h.p.hub.until(held).await;
    w.beats(15).await;
    assert_eq!((said(&w, "idle"), said(&w, "held")), (2, 1));
    w.beats(10).await;
    assert_eq!((said(&w, "idle"), said(&w, "held")), (2, 2));
    running.stop().await.unwrap();
    // The host's file can set another number.
    let mut opts = w.h.opts.clone();
    opts.tuning.state_beats = 3;
    let running = w.start_as(opts).await;
    w.beats(10).await;
    let again = said(&w, "held") - 2;
    assert!((3..=4).contains(&again), "{again}");
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_drain_waits_for_a_held_statement_that_failed() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    // The control seat's held statement goes out; the worker's fails.
    w.h.p.hub.cut("evt.bridge.seat", 1);
    let mut rules = worker_rules();
    rules["dispatch_hold"] = json!({"holds":[{"id":7,"by":"operator","reason":"maintenance",
        "at":"20261219T120000Z","host":PLAYED_HOST,"restart":true}]});
    w.h.change(rules).await;
    w.beats(2).await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.drain").is_empty())
        .await;
    let drain = &w.h.events("evt.bridge.drain")[0];
    assert_eq!(drain.body["outcome"], "stopped");
    assert!(
        drain.body["seats"]
            .as_array()
            .unwrap()
            .contains(&json!(worker("impl"))),
        "{}",
        drain.body
    );
    let held =
        w.h.events("evt.bridge.seat")
            .into_iter()
            .find(|s| s.body["state"] == "held" && s.body["seat"] == json!(worker("impl")))
            .unwrap();
    assert!(held.place.seq < drain.place.seq);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_stored_pin_binding_with_a_login_is_neither_stated_nor_served() {
    let mut w = W::new().await;
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let name = "doc.bridge.seat.worker.pin.demo.12";
    let stored = json!({"seat":worker("pin"),"repo":"demo","issue":12,
        "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
            "step":"dec-pin","request":"r"}]});
    bridge.doc_create(name, stored).await.unwrap();
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.answers(quiet());
    let bump = w
        .note("pin", "bump", "note.pin", json!({"text":"bump"}))
        .await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.beats(2).await;
    let pin = |e: &&Message| e.body["seat"]["role"] == "pin";
    let said: Vec<_> = messages(&w.h.p.hub, "evt.bridge.seat")
        .iter()
        .filter(pin)
        .map(|e| e.body["state"].clone())
        .collect();
    assert!(said.is_empty(), "{said:?}");
    assert!(!w.h.p.hub.events(&bump).contains(&Ev::Ack));
    assert!(w.roles.runs().iter().all(|r| r["role"] != "pin-updater"));
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn writer_starts_and_ends_pair_as_the_coordinator_reads_them() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    // A fresh assignment: its start is stated once roles has the tree, and
    // names the head there.
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let started = w.turns("started");
    assert_eq!(started[0].body["can_write"], true);
    assert_eq!(started[0].body["start_head"], H0);
    let ended = w.turns("ended");
    assert_eq!(ended[0].body["can_write"], true);
    assert_eq!(ended[0].body["start_head"], H0);
    assert_eq!(ended[0].body["end_head"], H1);
    // A busy one never prepares: its pair writes nothing. One that prepares,
    // and fails before its model runs, has a writing end where it started.
    w.roles.answer(
        2,
        json!({"outcome":"busy","why":"in-use","place_removed":false,"messages":[]}),
    );
    w.roles.answer(
        3,
        failed(
            json!({"record":{"phase":"ended","id":"TURN_ID","host":PLAYED_HOST,
            "seat":worker("impl"),"started_at":"20261218T000000Z","notes":[],
            "ended_at":"20261218T000000Z","duration_ms":0,"outcome":"failed",
            "family":null,"can_write":false}}),
        ),
    );
    for id in ["busy", "early"] {
        let place = w.assign(id).await;
        w.h.ack(&place).await;
    }
    // A passing release test is read-only in both statements.
    w.roles.answers(json!({"outcome":"clean","messages":[],
            "round_end":{"head":H1,"branch":"task","pushed":true,"commits":[]}}));
    let pass: Value = serde_json::from_slice(
        &std::fs::read(contracts().join("roles/note.test.v1.examples/ok/ready-pass.json")).unwrap(),
    )
    .unwrap();
    let about = kit::About {
        ask: Some("req-0104-7c1e".into()),
        head: pass["body"]["head"].as_str().map(Into::into),
        ..demo()
    };
    let to = json!(worker("impl"));
    tester_wrote(&w.h.p, &to, "req-0104-7c1e", &pass["body"]).await;
    let note = Draft::new("note.test", pass["body"].clone())
        .id("pass")
        .about(about);
    let tester = w.h.p.connect("tester");
    let place = tester
        .send_note_to(&worker("impl"), note)
        .await
        .unwrap()
        .place;
    w.h.ack(&place).await;
    let starts = w.turns("started");
    let ends: Vec<_> =
        w.h.events("evt.bridge.turn")
            .into_iter()
            .filter(|t| t.body["phase"] != "started")
            .collect();
    assert_eq!(starts.len(), 4);
    for half in [&starts[1].body, &ends[1].body] {
        assert_eq!(half["can_write"], false, "{half}");
        assert!(half["family"].is_null() && half.get("start_head").is_none());
        assert!(half.get("forge_has").is_none() && half.get("model").is_none());
    }
    let (start, end) = (&starts[2].body, &ends[2].body);
    assert_eq!(start["can_write"], true, "{start}");
    assert_eq!(start["start_head"], H1);
    assert_eq!(end["can_write"], true, "{end}");
    assert_eq!(end["end_head"], H1);
    assert_eq!(end["forge_has"], true);
    assert_eq!(end["family"], "gpt");
    assert_eq!(starts[3].body["can_write"], false);
    assert_eq!(ends[3].body["can_write"], false);
    running.stop().await.unwrap();
    // `check` plays every event through the coordinator's pair rules.
    w.check();
}

#[tokio::test(start_paused = true)]
async fn without_the_rules_a_stored_pin_with_a_login_is_not_stated_bound() {
    let w = W::new().await;
    let rules = w.h.p.connect("rules");
    let at = rules.doc_get(RULES).await.unwrap().unwrap().revision;
    rules.doc_delete(RULES, at).await.unwrap();
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let name = "doc.bridge.seat.worker.pin.demo.12";
    let stored = json!({"seat":worker("pin"),"repo":"demo","issue":12,
        "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
            "step":"dec-pin","request":"r"}]});
    bridge.doc_create(name, stored).await.unwrap();
    let running = w.start().await;
    // The loop answers requests only after it has taken every seat here.
    w.ask(here("review", 1)).await;
    let pin: Vec<_> = messages(&w.h.p.hub, "evt.bridge.seat")
        .into_iter()
        .filter(|e| e.body["seat"]["role"] == "pin")
        .map(|e| e.body["state"].clone())
        .collect();
    assert!(pin.is_empty(), "{pin:?}");
    running.stop().await.unwrap();
}

#[cfg(feature = "integration")]
async fn legacy_build(p: &Player, seat: &Value) -> Value {
    let row = json!({"id":"req-0104-7c1e","kind":"build","ref":"20261217-000000-aaaaaa"});
    builder_wrote(p, seat, "req-0104-7c1e", &row, "pass").await;
    row
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_legacy_desk_wait_holds_the_writer_until_its_own_task_closes() {
    let mut w = W::new().await;
    let seat = json!({"kind":"control","name":"desk"});
    let wait = legacy_build(&w.h.p, &seat).await;
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    bridge
        .doc_create(SEAT, json!({"seat":seat,"asks":[wait]}))
        .await
        .unwrap();
    w.roles.answers(wrote(H1));
    let running = w.start().await;
    w.bind("impl", 1).await;
    let work = w.assign("work").await;
    let coordinator = w.h.p.connect("coordinator");
    for (issue, kind) in [(13, "note.closed"), (12, "note.landed")] {
        let note = Draft::new(kind, json!({"text":"Over"}))
            .id(format!("over-{issue}"))
            .about(kit::About {
                issue: Some(issue),
                ..demo()
            });
        let closed = coordinator.send_note("desk", note).await.unwrap().place;
        w.h.ack(&closed).await;
        w.beats(1).await;
        if issue == 13 {
            assert_eq!(w.h.record().await["asks"], json!([wait]));
            assert!(w.roles.runs().is_empty());
        }
    }
    w.h.ack(&work).await;
    assert_eq!(w.h.record().await["asks"], json!([]));
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_topics_build_wait_keeps_the_tasks_tree_from_a_writer() {
    topic_build_wait(false).await;
}

/// The topic's ask is written while a queued writer, past the scan of the
/// trees, reads its thread: the writer's admission sees it (review 12329
/// item 7).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_topics_build_wait_written_after_the_scan_keeps_the_writer_out() {
    topic_build_wait(true).await;
}

/// The topic's turn asked for a build of the task, which was accepted.
async fn topic_asks(w: &W) {
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let live = bridge.doc_get(TOPIC).await.unwrap().unwrap();
    let mut asked = live.value.clone();
    let turn = asked["turns"][0]["body"]["id"].clone();
    asked["asks"] = json!([{"id":"req-0104-7c1e","kind":"build","turn":turn,
        "task":{"repo":"demo","issue":12}}]);
    bridge
        .doc_update(TOPIC, asked, live.revision)
        .await
        .unwrap();
}

async fn topic_build_wait(after_scan: bool) {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    if !after_scan {
        topic_asks(&w).await;
    }
    w.bind("impl", 1).await;
    let lookup = after_scan.then(|| w.h.p.hub.gate(&format!("get:{THREAD}")));
    let work = w.assign("work").await;
    if let Some(lookup) = lookup {
        // The writer is past the scan, with the tree free, and reads its
        // thread. The ask is written now.
        lookup.reached().await;
        topic_asks(&w).await;
        lookup.open();
    }
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.note")
                .iter()
                .any(|e| e.body["note"] == "work" && e.body["state"] == "taken")
        })
        .await;
    w.bind("review", 1).await;
    w.beats(1).await;
    assert_eq!(w.roles.runs().len(), 1);
    assert!(w.h.doc(DOC).await.get("turn").is_none());
    assert!(!w.h.p.hub.events(&work).contains(&Ev::Ack));
    // The build's note answers the topic; then the writer runs.
    w.roles.answers(wrote(H1));
    let about = kit::About {
        ask: Some("req-0104-7c1e".into()),
        ..demo()
    };
    let built = Draft::new(
        "note.build",
        w.build_of(
            &Seat::Topic {
                name: "desk".into(),
                repo: "demo".into(),
                issue: 12,
            },
            "req-0104-7c1e",
        )
        .await,
    )
    .id("built")
    .about(about);
    let builder = w.h.p.connect("builder");
    let topic = Seat::Topic {
        name: "desk".into(),
        repo: "demo".into(),
        issue: 12,
    };
    let place = builder.send_note_to(&topic, built).await.unwrap().place;
    w.h.ack(&place).await;
    w.h.ack(&work).await;
    // Both ran, the topic's turn and then the writer's. The two can overlap:
    // each run has its own slot, so each request is kept once (review 12329
    // item 13).
    assert_eq!(w.h.doc(TOPIC).await["turns"].as_array().unwrap().len(), 2);
    assert_eq!(w.h.doc(DOC).await["turns"].as_array().unwrap().len(), 1);
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 3, "{runs:#?}");
    let ids: std::collections::BTreeSet<_> =
        runs.iter().map(|r| r["turn_id"].to_string()).collect();
    assert_eq!(ids.len(), 3);
    let writer = runs.iter().filter(|r| r["seat"] == json!(worker("impl")));
    assert_eq!(writer.count(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The architect's sign-off and a review of one change share the task's tree
/// (hgl-ai#3440), and so does the designer's read of a contract change (hgl-ai#2691).
/// The coordinator sends each once: one that ran while the other had the tree would
/// end busy, and its proof would never come.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_review_waits_for_the_sign_off_that_has_the_tree() {
    two_readers("architect", true).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_sign_off_waits_for_the_review_that_has_the_tree() {
    two_readers("architect", false).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_review_waits_for_the_contract_read_that_has_the_tree() {
    two_readers("designer", true).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_contract_read_waits_for_the_review_that_has_the_tree() {
    two_readers("designer", false).await;
}

/// The rules with one control seat, named as its role.
#[cfg(feature = "integration")]
fn control_rules(role: &str) -> Value {
    let mut config = worker_rules();
    config["seat"] = json!([{"name":role,"role":role,"model":"model-a","account":"login"}]);
    config
}

/// The coordinator's request `note-<step>` to the designer's topic, as its
/// `contract_read.rs` writes it.
#[cfg(feature = "integration")]
async fn ask_read(w: &W, step: &str) -> Place {
    let topic = Seat::Topic {
        name: "designer".into(),
        repo: "demo".into(),
        issue: 12,
    };
    let about = kit::About {
        step: Some(step.into()),
        ..pull()
    };
    let note = Draft::new("note.assign", json!({"text":"Read the contract."}));
    let note = note.id(format!("note-{step}")).about(about);
    let hub = w.h.p.connect("coordinator");
    hub.send_note_to(&topic, note).await.unwrap().place
}

/// The pull request that is read.
#[cfg(feature = "integration")]
fn pull() -> kit::About {
    kit::About {
        pr: Some(40),
        head: Some(H1.into()),
        ..demo()
    }
}

#[cfg(feature = "integration")]
async fn two_readers(control: &str, control_first: bool) {
    const REVIEW: &str = "doc.bridge.seat.worker.review.demo.12";
    const STEP: &str = "read-41-7-demo-12";
    let topic = format!("doc.bridge.seat.topic.{control}.demo.12");
    let signs = control == "architect";
    let mut w = W::new().await;
    w.h.change(control_rules(control)).await;
    w.roles.claims();
    w.roles.hold(1);
    let running = w.start().await;
    w.bind("review", 1).await;
    // What each reader's run answers: its verdict on the asked head.
    let about = json!({"repo":"demo","issue":12,"pr":40,"head":H1});
    let read = {
        let mut read = about.clone();
        read["step"] = json!(STEP);
        read["ask"] = json!(format!("note-{STEP}"));
        read
    };
    let verdict = |of_control: bool| {
        let mut body = json!({"repo":"demo","pr":40,"head":H1,"main":H2,
            "verdict":"clean","evidence":"Read whole."});
        let (mut kind, mut of) = ("evt.roles.receipt", &about);
        if of_control && signs {
            kind = "evt.roles.signoff";
            body["kind"] = json!("signoff");
            body["limitations"] = json!("");
        } else if of_control {
            (kind, of) = ("evt.roles.done", &read);
            body = json!({"text":"The contract is right."});
        }
        json!({"outcome":"clean","messages":[{"kind":kind,"about":of,"body":body}],
            "run":{"session":format!("model-a-[{kind}]"),"result_ok":true}})
    };
    w.roles.answer(1, verdict(control_first));
    w.roles.answer(2, verdict(!control_first));
    let asked = if signs {
        "sign".to_owned()
    } else {
        format!("note-{STEP}")
    };
    let ask = async |of_control: bool| {
        let hub = w.h.p.connect("coordinator");
        if of_control && signs {
            let note = Draft::new("note.signoff", json!({"text":"Sign-off asked."}));
            let note = note.id("sign").about(pull());
            hub.send_note("architect", note).await.unwrap().place
        } else if of_control {
            ask_read(&w, STEP).await
        } else {
            let body = json!({"text":"Review asked.","review":{"round":1}});
            let note = Draft::new("note.review", body).id("look").about(pull());
            let to = worker("review");
            hub.send_note_to(&to, note).await.unwrap().place
        }
    };
    let (first, second, waits) = if control_first {
        (topic.as_str(), REVIEW, "look")
    } else {
        (REVIEW, topic.as_str(), asked.as_str())
    };
    let one = ask(control_first).await;
    // Prepared, so it has the tree.
    let doc = w.until(first, |d| d["turn"]["prepared"].is_object()).await;
    let two = ask(!control_first).await;
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.note")
                .iter()
                .any(|e| e.body["note"] == waits && e.body["state"] == "taken")
        })
        .await;
    w.beats(2).await;
    // It is kept, unspent, for as long as the first has the tree.
    assert_eq!(w.roles.runs().len(), 1);
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    let note = hub.doc_get(&format!("doc.bridge.note.{waits}")).await;
    assert!(note.unwrap().is_none_or(|n| n.value.get("end").is_none()));
    assert!(!w.h.p.hub.events(&two).contains(&Ev::Ack));
    w.end_turn(&doc["turn"]["id"]).await;
    // The end of the first starts it, with no other note and no beat.
    w.h.ack(&one).await;
    w.h.ack(&two).await;
    assert_eq!(w.roles.runs().len(), 2);
    for name in [first, second] {
        let turns = w.h.doc(name).await["turns"].clone();
        assert_eq!(turns.as_array().unwrap().len(), 1, "{turns:#}");
    }
    let mut kinds = vec!["evt.roles.receipt"];
    kinds.extend(signs.then_some("evt.roles.signoff"));
    for kind in kinds {
        let given = messages(&w.h.p.hub, kind);
        assert_eq!(given.len(), 1, "{kind}");
        assert_eq!(given[0].body["head"], H1);
        assert_eq!(given[0].body["verdict"], "clean");
    }
    let done = messages(&w.h.p.hub, "evt.roles.done");
    assert_eq!(done.len(), usize::from(!signs));
    for done in done {
        assert_eq!(json!(done.env.about), read);
    }
    running.stop().await.unwrap();
    w.check();
}

/// Three reads of one topic: one whose run failed after its done, one that is blocked
/// and one that names the read before it. Only the blocked one's word goes out.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_contract_read_says_done_only_for_its_own_request_and_a_clean_end() {
    let mut w = W::new().await;
    w.h.change(control_rules("designer")).await;
    let says = |kind: &str, about: Value| json!([{"kind":kind,"about":about,"body":{"text":"The contract."}}]);
    let ran = |messages: Value| {
        json!({"outcome":"clean","messages":messages,
            "run":{"session":"model-a-[designer-demo#12]","result_ok":true}})
    };
    let mut cut = failed(ran(json!([])));
    cut["messages"] = says("evt.roles.done", json!({}));
    w.roles.answer(1, cut);
    w.roles.answer(2, ran(says("evt.roles.blocked", json!({}))));
    let earlier = json!({"step":"read-2-7-demo-12"});
    w.roles.answer(3, ran(says("evt.roles.done", earlier)));
    let running = w.start().await;
    for n in 1..=3 {
        let place = ask_read(&w, &format!("read-{n}-7-demo-12")).await;
        w.h.ack(&place).await;
    }
    assert!(w.h.events("evt.roles.done").is_empty());
    let blocked = w.h.events("evt.roles.blocked");
    assert_eq!(blocked.len(), 1);
    let mut about = json!(pull());
    about["step"] = json!("read-2-7-demo-12");
    about["ask"] = json!("note-read-2-7-demo-12");
    assert_eq!(json!(blocked[0].env.about), about);
    let doc = w.h.doc("doc.bridge.seat.topic.designer.demo.12").await;
    let turns = doc["turns"].as_array().unwrap().iter();
    let ends: Vec<_> = turns.map(|t| t["body"]["outcome"].clone()).collect();
    assert_eq!(ends, ["failed", "clean", "failed"]);
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_bound_statement_lost_before_a_bind_to_another_host_is_made_there() {
    lost_bound_statement(false).await;
}

/// The rules drop the first binding's account before the move: the
/// statement accepted at bind time is still made (review 12311 item 8).
#[tokio::test(start_paused = true)]
async fn a_bound_statement_lost_before_its_account_goes_is_still_made() {
    lost_bound_statement(true).await;
}

async fn lost_bound_statement(account_goes: bool) {
    let mut w = W::new().await;
    let mut rules = worker_rules();
    rules["seat"] = json!([]);
    w.h.change(rules.clone()).await;
    let running = w.start().await;
    let (second, _theirs) = w.second().await;
    w.h.p.hub.cut("evt.bridge.seat", 0);
    assert_eq!(w.ask(here("impl", 1)).await["state"], "done");
    assert!(w.seats("bound").is_empty());
    if account_goes {
        rules["accounts"].as_object_mut().unwrap().remove("login");
        for mix in rules["mix"].as_array_mut().unwrap() {
            mix["models"] = json!([{"model":"model-b","accounts":["other"]}]);
        }
        w.h.change(rules).await;
    }
    // The worker moves before this host tries again: the other states both.
    assert_eq!(w.ask(there("impl", 2)).await["state"], "done");
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.seat")
                .iter()
                .filter(|e| e.body["state"] == "bound")
                .count()
                == 2
        })
        .await;
    let bound: Vec<_> = w
        .seats("bound")
        .iter()
        .map(|b| (b["binding"]["number"].clone(), b["host"].clone()))
        .collect();
    assert_eq!(
        bound,
        [(json!(1), json!(PLAYED_HOST)), (json!(2), json!("second"))]
    );
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_close_whose_notes_did_not_all_go_runs_again_and_sends_each_once() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let layer = |name: &str| {
        let path = format!("roles/note.distil.v1.examples/ok/{name}.json");
        let example: Value =
            serde_json::from_slice(&std::fs::read(contracts().join(path)).unwrap()).unwrap();
        json!({"kind":"note.distil","to":{"kind":"control","name":"desk"},
            "body":example["body"]})
    };
    w.roles.desk_answers(quiet());
    // The second layer of the first close cannot go.
    let mut lost = layer("role");
    lost["to"] = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
    w.roles.answer(
        2,
        json!({"outcome":"clean","place_removed":true,"messages":[layer("project"),lost]}),
    );
    w.roles
        .answers(json!({"outcome":"clean","place_removed":true,
        "messages":[layer("project"),layer("role")]}));
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.h.ack(&landed).await;
    let doc = w.until(DOC, |d| d["closing"].is_object()).await;
    assert!(doc.get("ended").is_none() && doc["cleared"] != true);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.until(DOC, |d| d["cleared"] == true).await;
    let distils: Vec<_> =
        w.h.p
            .hub
            .stored()
            .into_iter()
            .filter_map(|s| s.decode().ok())
            .filter(|m| m.env.kind == "note.distil")
            .collect();
    let layers: Vec<_> = distils.iter().map(|m| m.body["layer"].clone()).collect();
    assert_eq!(layers, [json!("project"), json!("role")]);
    // The desk takes each layer once, in whatever order its turns run.
    for distil in &distils {
        w.h.ack(&distil.place).await;
    }
    let runs = w.roles.runs();
    let kind = |k: &str| runs.iter().filter(|r| r["seat"]["kind"] == k).count();
    assert_eq!((kind("worker"), kind("control")), (3, 2));
    let mut taken: Vec<_> = runs
        .iter()
        .filter(|r| r["seat"]["kind"] == "control")
        .map(|r| r["notes"][0]["note"]["env"]["id"].clone())
        .collect();
    let mut sent: Vec<_> = distils.iter().map(|m| json!(m.env.id)).collect();
    taken.sort_by_key(|v| v.to_string());
    sent.sort_by_key(|v| v.to_string());
    assert_eq!(taken, sent);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_topics_busy_close_runs_again_under_the_seat_and_holds_later_notes() {
    let mut w = W::new().await;
    let mut config = worker_rules();
    config["context"] = json!({"distil":["designer"]});
    w.h.change(config).await;
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    w.roles.answer(
        2,
        json!({"outcome":"busy","why":"in-use","place_removed":false,"messages":[]}),
    );
    let hub = w.h.p.connect("coordinator");
    let closed = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let closed = hub.send_note("desk", closed).await.unwrap().place;
    w.h.ack(&closed).await;
    let doc = w.until(TOPIC, |d| d["closing"].is_object()).await;
    assert!(doc.get("ended").is_none());
    // A later note of the task waits for the close, then goes with the topic.
    // The seat's beat after the note is taken ends the step that admits it.
    let late = w.h.send_task("late").await;
    w.h.p
        .hub
        .until(|hub| {
            let kinds: Vec<_> = hub
                .stored()
                .into_iter()
                .filter_map(|s| s.decode().ok())
                .map(|m| (m.env.kind.clone(), m.body.to_string()))
                .collect();
            kinds
                .iter()
                .position(|(k, b)| k == "evt.bridge.note" && b.contains("\"late\""))
                .is_some_and(|at| kinds[at..].iter().any(|(k, _)| k == "evt.bridge.seat"))
        })
        .await;
    assert_eq!(w.roles.runs().len(), 2);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    let doc = w.until(TOPIC, |d| d.get("cleared_by").is_some()).await;
    assert!(doc.get("closing").is_none());
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[2]["notes"][0]["note"]["env"]["id"], "closed");
    w.h.ack(&late).await;
    assert_eq!(w.h.doc("doc.bridge.note.late").await["end"]["kind"], "drop");
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_topics_close_cut_by_a_restart_runs_again_once() {
    let mut w = W::new().await;
    let mut config = worker_rules();
    config["context"] = json!({"distil":["designer"]});
    w.h.change(config).await;
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    w.roles.hold(2);
    let hub = w.h.p.connect("coordinator");
    let closed = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let closed = hub.send_note("desk", closed).await.unwrap().place;
    w.until(TOPIC, |d| d.get("turn").is_some()).await;
    w.h.p
        .hub
        .until(|hub| messages(hub, "evt.bridge.turn").len() >= 3)
        .await;
    running.stop().await.unwrap();
    // The stop can cut the script's count short: the next run is not held.
    std::fs::remove_file(w.roles.0.join("hold.2")).unwrap();
    let running = w.start().await;
    w.until(TOPIC, |d| d["closing"].is_object()).await;
    // The note, delivered again, is the close's: it does not run again by
    // itself, and the close does once its time comes.
    w.h.ack(&closed).await;
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    let doc = w.until(TOPIC, |d| d.get("cleared_by").is_some()).await;
    assert!(doc.get("closing").is_none());
    // The cut close, then the close run again: once.
    assert_eq!(doc["turns"].as_array().unwrap().len(), 3);
    let runs = w.roles.runs();
    assert_eq!(
        runs.last().unwrap()["notes"][0]["note"]["env"]["id"],
        "closed"
    );
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_while_a_topic_admits_a_note_settles_the_seats_own_ask() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    running.stop().await.unwrap();
    // The seat asked about the task before it had a topic.
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let live = bridge.doc_get(SEAT).await.unwrap().unwrap();
    let mut staged = live.value.clone();
    staged["asks"] = json!([{"id":"q-0123abcd","kind":"question","turn":"20261218T000000Z-played-host-desk-staged",
        "task":{"repo":"demo","issue":12}}]);
    bridge
        .doc_update(SEAT, staged, live.revision)
        .await
        .unwrap();
    let seen = messages(&w.h.p.hub, "evt.bridge.seat").len();
    let running = w.start().await;
    w.h.p
        .hub
        .until(|hub| messages(hub, "evt.bridge.seat").len() > seen)
        .await;
    // Its answer starts a topic turn; the bridge stops after the note's claim
    // and before the seat's ask is retired.
    let settle = w.h.p.hub.gate(&format!("put:{SEAT}"));
    let answer = Draft::new("note.answer", json!({"text":"Yes"}))
        .id("answer")
        .about(kit::About {
            ask: Some("q-0123abcd".into()),
            ..demo()
        });
    let owner = w.h.p.connect("owner");
    let answer = owner.send_note("desk", answer).await.unwrap().place;
    // The topic keeps the claim until the seat's ask is retired.
    settle.reached().await;
    assert_eq!(
        w.h.doc("doc.bridge.note.answer").await["end"]["kind"],
        "turn"
    );
    let topic = w.h.doc(TOPIC).await;
    assert_eq!(topic["turn"]["claim"]["match"]["id"], "q-0123abcd");
    assert_eq!(w.h.doc(SEAT).await["asks"][0]["id"], "q-0123abcd");
    running.stop().await.unwrap();
    settle.open();
    // The restart finishes the claim.
    let running = w.start().await;
    w.until(SEAT, |d| d.get("asks").is_none_or(|a| a == &json!([])))
        .await;
    w.h.ack(&answer).await;
    assert_eq!(
        w.h.doc("doc.bridge.note.answer").await["end"]["kind"],
        "turn"
    );
    running.stop().await.unwrap();
    w.check();
}

/// A passing release test that a restart cuts short is read-only: it leaves
/// no round end, and the next writer's chain holds (review 12311 item 2).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_passing_release_test_cut_by_a_restart_leaves_no_round_end() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.answer(1, wrote(H1));
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.roles.hold(2);
    let pass: Value = serde_json::from_slice(
        &std::fs::read(contracts().join("roles/note.test.v1.examples/ok/ready-pass.json")).unwrap(),
    )
    .unwrap();
    let about = kit::About {
        ask: Some("req-0104-7c1e".into()),
        head: pass["body"]["head"].as_str().map(Into::into),
        ..demo()
    };
    let to = json!(worker("impl"));
    tester_wrote(&w.h.p, &to, "req-0104-7c1e", &pass["body"]).await;
    let note = Draft::new("note.test", pass["body"].clone())
        .id("pass")
        .about(about);
    let tester = w.h.p.connect("tester");
    let place = tester
        .send_note_to(&worker("impl"), note)
        .await
        .unwrap()
        .place;
    w.h.p
        .hub
        .until(|hub| messages(hub, "evt.bridge.turn").len() >= 3)
        .await;
    running.stop().await.unwrap();
    // The stop can cut the script's count short: the next run is not held.
    std::fs::remove_file(w.roles.0.join("hold.2")).unwrap();
    w.roles.answers(wrote(H2));
    let running = w.start().await;
    w.h.ack(&place).await;
    let next = w.assign("next").await;
    w.h.ack(&next).await;
    assert!(w.turns("round-end-done").is_empty());
    let started = w.turns("started");
    assert_eq!(started[1].body["can_write"], false);
    assert_eq!(started.last().unwrap().body["start_head"], H1);
    running.stop().await.unwrap();
    w.check();
}

/// A hold of the control seat set between two attempts of a topic's close
/// holds the next attempt (review 12311 item 5).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_topics_close_run_again_waits_for_a_hold_of_its_seat() {
    let mut w = W::new().await;
    let mut config = worker_rules();
    config["context"] = json!({"distil":["designer"]});
    w.h.change(config.clone()).await;
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    w.roles.answer(
        2,
        json!({"outcome":"busy","why":"in-use","place_removed":false,"messages":[]}),
    );
    let hub = w.h.p.connect("coordinator");
    let closed = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let closed = hub.send_note("desk", closed).await.unwrap().place;
    w.h.ack(&closed).await;
    w.until(TOPIC, |d| d["closing"].is_object()).await;
    let mut held = config.clone();
    held["dispatch_hold"] = json!({"holds":[hold()]});
    w.h.change(held).await;
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.seat")
                .iter()
                .any(|e| e.body["seat"]["name"] == "desk" && e.body["state"] == "held")
        })
        .await;
    w.beats(2).await;
    assert_eq!(w.roles.runs().len(), 2);
    assert!(w.h.doc(TOPIC).await.get("turn").is_none());
    w.h.change(config).await;
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.until(TOPIC, |d| d.get("cleared_by").is_some()).await;
    assert_eq!(w.roles.runs().len(), 3);
    running.stop().await.unwrap();
    w.check();
}

/// A topic's closure settles the seat's own ask before its closing write, so
/// a restart between the two leaves no draft for a replay to send (review
/// 12311 item 6).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_topic_closure_settles_the_seats_own_ask_before_it_ends_the_topic() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    running.stop().await.unwrap();
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let live = bridge.doc_get(SEAT).await.unwrap().unwrap();
    let mut staged = live.value.clone();
    staged["asks"] = json!([{"id":"q-0123abcd","kind":"question",
        "turn":"20261218T000000Z-played-host-desk-staged","task":{"repo":"demo","issue":12}}]);
    bridge
        .doc_update(SEAT, staged, live.revision)
        .await
        .unwrap();
    let seen = messages(&w.h.p.hub, "evt.bridge.seat").len();
    let running = w.start().await;
    w.h.p
        .hub
        .until(|hub| messages(hub, "evt.bridge.seat").len() > seen)
        .await;
    let settle = w.h.p.hub.gate(&format!("put:{SEAT}"));
    let closed = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let coordinator = w.h.p.connect("coordinator");
    let closed = coordinator.send_note("desk", closed).await.unwrap().place;
    settle.reached().await;
    assert!(w.h.doc(TOPIC).await.get("ended").is_none());
    settle.open();
    w.until(TOPIC, |d| d.get("cleared_by").is_some()).await;
    assert!(
        w.h.doc(SEAT)
            .await
            .get("asks")
            .is_none_or(|a| a == &json!([]))
    );
    w.h.ack(&closed).await;
    running.stop().await.unwrap();
    w.check();
}

/// A topic's build wait holds the tree from a worker's round end too: the
/// round end of a turn a restart cut short waits for the build's note
/// (review 12311 item 7).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_topics_build_wait_holds_the_tree_from_a_round_end() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    w.bind("impl", 1).await;
    w.roles.hold(2);
    let cut = w.assign("cut").await;
    w.until(DOC, |d| d.get("turn").is_some()).await;
    w.h.p
        .hub
        .until(|hub| messages(hub, "evt.bridge.turn").len() >= 3)
        .await;
    running.stop().await.unwrap();
    std::fs::remove_file(w.roles.0.join("hold.2")).unwrap();
    w.roles
        .answers(json!({"outcome":"clean","messages":[],"owed_end":paid(H1, true)}));
    // Meanwhile the topic's turn asked for a build of the task.
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let live = bridge.doc_get(TOPIC).await.unwrap().unwrap();
    let mut asked = live.value.clone();
    let turn = asked["turns"][0]["body"]["id"].clone();
    asked["asks"] = json!([{"id":"req-0104-7c1e","kind":"build","turn":turn,
        "task":{"repo":"demo","issue":12}}]);
    bridge
        .doc_update(TOPIC, asked, live.revision)
        .await
        .unwrap();
    let running = w.start().await;
    w.beats(2).await;
    assert!(w.turns("round-end-done").is_empty());
    assert!(w.h.doc(DOC).await["turn"].get("first").is_none());
    // The build's note answers the topic; then the round end runs.
    let about = kit::About {
        ask: Some("req-0104-7c1e".into()),
        ..demo()
    };
    let built = Draft::new(
        "note.build",
        w.build_of(
            &Seat::Topic {
                name: "desk".into(),
                repo: "demo".into(),
                issue: 12,
            },
            "req-0104-7c1e",
        )
        .await,
    )
    .id("built")
    .about(about);
    let builder = w.h.p.connect("builder");
    let topic = Seat::Topic {
        name: "desk".into(),
        repo: "demo".into(),
        issue: 12,
    };
    let place = builder.send_note_to(&topic, built).await.unwrap().place;
    w.h.ack(&place).await;
    w.h.ack(&cut).await;
    assert!(!w.turns("round-end-done").is_empty());
    running.stop().await.unwrap();
    w.check();
}

/// A displaced turn's note is acknowledged only once the displacing end is
/// out, though its first publication fails (review 12311 item 11).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_displaced_turns_note_waits_for_the_displacing_end() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, _theirs) = w.second().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    let lost = w.assign("lost").await;
    w.until(DOC, |d| d["turn"]["start"].is_object()).await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    // The binder's first publication of the end it decides fails.
    w.h.p.hub.cut("evt.bridge.turn", 0);
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let moved = w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
    assert_ne!(moved["turns"][0]["published"], true);
    assert!(w.turns("ended").is_empty());
    assert!(!w.h.p.hub.events(&lost).contains(&Ev::Ack));
    // At a beat the end goes out; then each host acknowledges its own copy,
    // also the old one, whose binding is void and released (review 12329
    // item 8).
    w.beats(1).await;
    w.acked_by(&lost, 2).await;
    assert_eq!(w.turns("ended").len(), 1);
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// A bind over a closing worker keeps the close: it runs again under the new
/// binding, with the note it kept, and its notes go once (review 12311 item 4).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_close_displaced_by_a_bind_runs_again_there() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let path = "roles/note.distil.v1.examples/ok/project.json";
    let example: Value =
        serde_json::from_slice(&std::fs::read(contracts().join(path)).unwrap()).unwrap();
    let mut last = quiet();
    last["place_removed"] = json!(true);
    last["messages"] = json!([{"kind":"note.distil","to":{"kind":"control","name":"desk"},
        "body":example["body"]}]);
    w.roles.hold(2);
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.until(DOC, |d| d["turn"]["ends_task"].is_u64()).await;
    theirs.answers(last);
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let doc = w.until(DOC, |d| d["closing"].is_object()).await;
    assert!(doc.get("ended").is_none());
    w.h.ack(&landed).await;
    w.beats(1).await;
    let doc = w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    assert!(doc.get("closing").is_none());
    let runs = theirs.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["notes"][0]["note"]["env"]["id"], "landed");
    let distils =
        w.h.p
            .hub
            .stored()
            .into_iter()
            .filter_map(|s| s.decode().ok())
            .filter(|m| m.env.kind == "note.distil")
            .count();
    assert_eq!(distils, 1);
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// A close whose command gives no result has not closed: it runs again
/// (review 12311 item 4).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_close_whose_command_gives_no_result_runs_again() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    std::fs::write(w.roles.0.join("answer.2"), "").unwrap();
    w.roles
        .answers(json!({"outcome":"clean","messages":[],"place_removed":true}));
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.h.ack(&landed).await;
    let doc = w.until(DOC, |d| d["closing"].is_object()).await;
    assert!(doc.get("ended").is_none());
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    let doc = w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    assert!(doc.get("closing").is_none());
    running.stop().await.unwrap();
    w.check();
}

/// A debug or test turn cut by a restart has its probe branch's round end
/// run alone. Neither the debt nor its payment is stated: a later Ready's
/// chain holds, and the task waits for no push (review 12329 item 9).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_probes_round_end_after_a_restart_is_stated_to_nobody() {
    for role in ["debug", "test"] {
        let mut w = W::new().await;
        let running = w.start().await;
        w.bind(role, 1).await;
        w.roles.hold(1);
        let probe = w
            .note(role, "probe", "note.assign", json!({"text":"probe"}))
            .await;
        w.h.p
            .hub
            .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
            .await;
        let name = format!("doc.bridge.seat.worker.{role}.demo.12");
        let cut = w.h.doc(&name).await["turn"].clone();
        running.stop().await.unwrap();
        std::fs::remove_file(w.roles.0.join("hold.1")).unwrap();
        // The forge refuses the first run alone; the next note's turn pays.
        w.roles.answers(
            json!({"outcome":"failed","messages":[],"owed_end":paid(H1, false),
                "failure":{"turn_id":"TURN_ID","why":"push refused",
                    "ending":{"kind":"crashed","why":"push refused"}}}),
        );
        let running = w.start().await;
        w.h.ack(&probe).await;
        let doc = w.until(&name, |d| d["turns"][1]["published"] == true).await;
        assert_eq!(doc["turns"][0]["owed"]["host"], PLAYED_HOST, "{role}");
        assert_eq!(doc["turns"][0]["owed"]["refusal"], "hook declined again");
        let failed = &w.turns("failed")[0];
        assert_eq!(json!(failed.env.id), cut["end_id"]);
        assert_eq!(failed.body["can_write"], false, "{role}");
        assert!(failed.body.get("forge_has").is_none(), "{role}");
        assert!(failed.body.get("owed_host").is_none(), "{role}");
        assert!(w.push_waits().is_empty(), "{role}");
        w.roles.answers(alone(H1));
        let again = w
            .note(role, "again", "note.assign", json!({"text":"again"}))
            .await;
        w.h.ack(&again).await;
        let doc = w.until(&name, |d| d["turns"][2]["published"] == true).await;
        assert_eq!(
            w.roles.runs().last().unwrap()["owed"]["turn"],
            cut["end_id"]
        );
        assert!(doc["turns"][0].get("owed").is_none(), "{role}: {doc:#}");
        assert!(w.turns("round-end-done").is_empty(), "{role}");
        assert!(w.push_waits().is_empty(), "{role}");
        // The implementor's Ready chain is the task's alone.
        std::fs::remove_file(w.h.opts.data_dir.join("head")).unwrap();
        w.bind("impl", 1).await;
        w.roles.answers(wrote(H1));
        let first = w.assign("first").await;
        w.h.ack(&first).await;
        running.stop().await.unwrap();
        w.check();
    }
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_topic_that_was_never_tracked_keeps_its_tree_from_a_writer() {
    untracked_topic(false).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_untracked_topics_wait_written_after_the_scan_keeps_the_writer_out() {
    untracked_topic(true).await;
}

/// The seat lists a topic whose first tracking read fails: it has no loop
/// here, only its seat's record (review 12329 round 2, item 1).
async fn untracked_topic(after_scan: bool) {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    running.stop().await.unwrap();
    // The tracking read finds another seat's document and fails.
    w.amend(PLAYED_HOST, TOPIC, |d| d["seat"]["issue"] = json!(13))
        .await;
    let asks = |d: &mut Value| d["asks"] = json!([build(ASK)]);
    if !after_scan {
        w.amend(PLAYED_HOST, TOPIC, asks).await;
    }
    let running = w.start().await;
    w.bind("impl", 1).await;
    let lookup = after_scan.then(|| w.h.p.hub.gate(&format!("get:{THREAD}")));
    let work = w.assign("work").await;
    if let Some(lookup) = lookup {
        lookup.reached().await;
        w.amend(PLAYED_HOST, TOPIC, asks).await;
        lookup.open();
    }
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.note")
                .iter()
                .any(|e| e.body["note"] == "work" && e.body["state"] == "taken")
        })
        .await;
    w.beats(2).await;
    assert_eq!(w.roles.runs().len(), 1);
    assert!(w.h.doc(DOC).await.get("turn").is_none());
    // Once it can be read, its answer comes, and then the writer runs.
    w.roles.answers(wrote(H1));
    w.amend(PLAYED_HOST, TOPIC, |d| d["seat"]["issue"] = json!(12))
        .await;
    w.beats(1).await;
    let topic = Seat::Topic {
        name: "desk".into(),
        repo: "demo".into(),
        issue: 12,
    };
    let place = w.built(&topic, "built", ASK).await;
    w.h.ack(&place).await;
    w.h.ack(&work).await;
    assert_eq!(w.roles.runs().len(), 3);
    running.stop().await.unwrap();
    w.check();
}

/// The closure ends the worker's build wait at once, and nothing else: a
/// debug send that a replay may be publishing is confirmed before the
/// closure's turn retires it (review 12329 round 2, item 2).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_closure_after_a_restart_leaves_a_marked_send_to_its_replay() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let cut = w.cut_waiting(running).await;
    let sender = w.h.p.identity("bridge");
    w.amend(PLAYED_HOST, DOC, |d| {
        let task = json!({"repo":"demo","issue":12});
        d["asks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"kind":"debug","id":"pending",
            "turn":cut["id"],"task":task,"event_id":"pending"}));
        d["events"] = json!([{"kind":"evt.roles.asked","v":1,"id":"pending",
            "role":"implementor","sender":sender,"turn":cut["id"],"publishing":true,
            "account":"login","model":"model-a",
            "about":{"repo":"demo","issue":12,"ask":"pending"},
            "body":{"ask":"debug","run":"20261218-170500-9c2e41","text":"Investigate"}}]);
    })
    .await;
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.roles.answer(2, alone(H1));
    w.roles
        .answers(json!({"outcome":"clean","messages":[],"place_removed":true}));
    // The replay's first publication fails: the send stays to be made.
    w.h.p.hub.cut("evt.roles.asked", 0);
    let running = w.start().await;
    let doc = w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    if w.h.events("evt.roles.asked").is_empty() {
        let asks = doc["asks"].as_array().unwrap();
        assert!(asks.iter().any(|a| a["id"] == "pending"), "{doc:#}");
        assert_eq!(doc["events"][0]["id"], "pending");
        assert!(doc.get("ended").is_none());
        w.beats(1).await;
    }
    w.h.ack(&landed).await;
    let doc = w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    assert_eq!(doc["asks"], json!([]));
    // It was published, before the closure's turn began.
    let asked = w.h.events("evt.roles.asked");
    assert_eq!(asked.len(), 1);
    let closing = w.turns("started").pop().unwrap();
    assert_eq!(closing.body["notes"][0]["id"], "landed");
    assert!(asked[0].place.seq < closing.place.seq);
    assert_eq!(
        notes_of(&w.roles.runs()[1..]),
        [Value::Null, json!("landed")]
    );
    running.stop().await.unwrap();
    w.check();
}

/// A bridge that a bind moved the worker from, held at its write for the
/// closure, ends none of the new binding's asks (review 12329 round 2,
/// item 3).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_former_hosts_closure_ends_no_ask_of_the_new_binding() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.cut_waiting(running).await;
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    // The new host takes the closure too, and a hold keeps it from running it.
    let mut rules = worker_rules();
    rules["dispatch_hold"]["holds"] = json!([{"id":8,"by":"operator",
        "reason":"maintenance","at":"20261219T120000Z","host":"second"}]);
    w.h.change(rules).await;
    let (second, theirs) = w.second().await;
    w.roles.answers(alone(H1));
    let write = w.h.p.hub.gate(&format!("put:{DOC}"));
    let running = w.start().await;
    write.reached().await;
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let theirs_ask = build("req-0205-aaaa");
    w.amend("second", DOC, |d| {
        d["asks"].as_array_mut().unwrap().push(theirs_ask.clone())
    })
    .await;
    write.open();
    w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
    w.beats(1).await;
    let doc = w.h.doc(DOC).await;
    let asks = doc["asks"].as_array().unwrap();
    assert!(asks.contains(&theirs_ask), "{doc:#}");
    assert!(doc.get("turn").is_none());
    assert!(!w.h.p.hub.events(&landed).contains(&Ev::Ack));
    assert!(theirs.runs().is_empty());
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// The desk moved while a topic was idle: the topic follows at its next note
/// only, and until then its old binding stops no worker of the task (review
/// 12329 round 2, item 4).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_idle_topic_of_a_moved_desk_stops_no_worker() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    let mut config = worker_rules();
    config["seat"][0]["account"] = json!("other");
    config["seat"][0]["model"] = json!("model-b");
    w.h.change(config).await;
    w.until(SEAT, |d| d.get("serving").is_none()).await;
    let (second, theirs) = w.second().await;
    theirs.answers(wrote(H1));
    w.until(SEAT, |d| d["serving"] == "second").await;
    let reply = w.ask(there("impl", 1)).await;
    assert_eq!(reply["state"], "done", "{reply}");
    // A wait of the idle topic still holds the tree.
    w.amend(PLAYED_HOST, TOPIC, |d| d["asks"] = json!([build(ASK)]))
        .await;
    let work = w.assign("work").await;
    w.beats(2).await;
    assert!(theirs.runs().is_empty());
    // The operator ends it. The desk's host answers, though the topic's
    // binding names the old one (review 12494 item 5).
    let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    let body = json!({"wait":{"seat":topic,"task":{"repo":"demo","issue":12},"ask":ASK},
        "decision":{"action":"end"},"reason":"cancel"});
    let id = w.h.p.ask("bridge", "run", body).unwrap();
    w.h.p.hub.until(|_| w.h.p.reply(&id).is_some()).await;
    let reply = w.h.p.reply(&id).unwrap().body;
    assert_eq!(reply["state"], "done", "{reply}");
    let ended = w.h.p.hub.writes();
    let ended = ended.iter().rfind(|x| x.name == TOPIC).unwrap();
    assert_eq!(ended.writer, "bridge.second");
    assert_eq!(ended.value["asks"], json!([]));
    w.h.ack(&work).await;
    assert_eq!(notes_of(&theirs.runs()), [json!("work")]);
    let topic = w.h.doc(TOPIC).await;
    assert_eq!(topic["bindings"].as_array().unwrap().len(), 1);
    assert_eq!(topic["bindings"][0]["host"], PLAYED_HOST);
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// The contract's own documents: their build ask names no task. The closure
/// of the worker's task or a cancellation ends that wait, and the owed round
/// end runs (review 12329 round 2, item 5).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_wait_that_names_no_task_ends_with_the_workers_task_or_a_cancellation() {
    for example in ["worker-running", "round-end-owed"] {
        for closes in [true, false] {
            wait_without_a_task(example, closes).await;
        }
    }
}

async fn wait_without_a_task(example: &str, closes: bool) {
    let mut w = W::new().await;
    let path = format!("bridge/doc.bridge.seat.v2.examples/ok/{example}.json");
    let mut doc: Value =
        serde_json::from_slice(&std::fs::read(contracts().join(path)).unwrap()).unwrap();
    doc["bindings"][0]["host"] = json!(PLAYED_HOST);
    doc["bindings"][0]["account"] = json!("login");
    doc["bindings"][0]["model"] = json!("model-a");
    doc.as_object_mut().unwrap().remove("handoff");
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    for turn in doc["turns"].as_array_mut().unwrap() {
        turn["body"]["host"] = json!(PLAYED_HOST);
        if turn["owed"].is_object() {
            turn["body"]["owed_host"] = json!(PLAYED_HOST);
            turn["owed"]["host"] = json!(PLAYED_HOST);
        }
        let end = Draft::new("evt.bridge.turn", turn["body"].clone()).v(2);
        hub.publish(end.id(turn["id"].as_str().unwrap()))
            .await
            .unwrap();
    }
    if let Some(turn) = doc.get("turn") {
        retain(&w, turn, &doc["turns"][0]["body"]["end_head"]).await;
        hub.doc_create(
            &format!("doc.bridge.note.{}", turn["notes"][0].as_str().unwrap()),
            json!({"seat":worker("impl"),"note":turn["notes"][0],
                "end":{"kind":"turn","turn":turn["id"],"at":turn["started_at"]}}),
        )
        .await
        .unwrap();
    }
    assert_eq!(doc["asks"][0]["id"], ASK);
    assert!(doc["asks"][0].get("task").is_none());
    // The round end pays the head that was committed, where one was.
    let owing = doc["turns"].as_array().unwrap().iter().rev();
    let committed = owing
        .filter(|t| t["owed"].is_object())
        .find_map(|t| {
            t["owed"]["committed"]
                .as_str()
                .or(t["body"]["end_head"].as_str())
        })
        .unwrap_or(H1)
        .to_owned();
    hub.doc_create(DOC, doc).await.unwrap();
    w.roles.answer(1, alone(&committed));
    w.roles
        .answers(json!({"outcome":"clean","messages":[],"place_removed":true}));
    let running = w.start().await;
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.seat")
                .iter()
                .any(|e| e.body["seat"] == json!(worker("impl")) && e.body["state"] == "waiting")
        })
        .await;
    w.beats(1).await;
    assert!(w.roles.runs().is_empty(), "{example}");
    if closes {
        let landed = w
            .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
            .await;
        w.h.ack(&landed).await;
        w.until(DOC, |d| d.get("cleared_by").is_some()).await;
        assert_eq!(notes_of(&w.roles.runs()), [Value::Null, json!("landed")]);
    } else {
        let body = json!({"wait":{"seat":worker("impl"),"task":{"repo":"demo","issue":12},
            "ask":ASK},"decision":{"action":"end"},"reason":"cancel"});
        let id = w.h.p.ask("bridge", "run", body).unwrap();
        w.h.p.hub.until(|_| w.h.p.reply(&id).is_some()).await;
        assert_eq!(w.h.p.reply(&id).unwrap().body["state"], "done", "{example}");
    }
    let doc = w
        .until(DOC, |d| {
            d["turns"][1]["owed"]["done"]["published"] == true && d["turns"][2]["published"] == true
        })
        .await;
    assert_eq!(doc["asks"], json!([]), "{example}");
    assert!(w.roles.runs()[0].get("notes").is_none());
    assert!(w.push_waits().is_empty());
    running.stop().await.unwrap();
    w.check();
}

/// The answer's turn comes before the work queued ahead of it, also where a
/// second restart follows the round end that the answer let run (review 12329
/// round 2, item 6).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_answer_goes_before_queued_work_through_two_restarts() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let cut = w.cut_waiting(running).await;
    let queued = w.assign("queued").await;
    let answer = w.built(&worker("impl"), "built", ASK).await;
    w.roles.answers(alone(H1));
    // Run 2, the round end alone, is cut by the second restart.
    w.roles.hold(2);
    let running = w.start().await;
    let doc = w.until(DOC, |d| d["turn"].get("first").is_some()).await;
    assert_eq!(doc["turn"]["id"], cut["id"]);
    assert_eq!(doc["asks"][0]["id"], ASK);
    running.stop().await.unwrap();
    std::fs::write(w.roles.0.join("run.2"), "{}").unwrap();
    std::fs::remove_file(w.roles.0.join("hold.2")).unwrap();
    w.roles.answer(3, alone(H1));
    w.roles.answers(quiet());
    let running = w.start().await;
    w.h.ack(&answer).await;
    w.h.ack(&queued).await;
    assert_eq!(
        notes_of(&w.roles.runs()[2..]),
        [Value::Null, json!("built"), json!("queued")]
    );
    assert_eq!(w.h.doc(DOC).await["asks"], json!([]));
    running.stop().await.unwrap();
    w.check();
}

/// Two workers of one tree each await a build, one with a turn cut short.
/// Each answer ends its worker's wait though the other keeps the tree, and
/// the turns still go one at a time (review 12329 round 2, item 7).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn two_answered_waits_in_one_tree_do_not_hold_each_other() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.bind("review", 1).await;
    w.cut_waiting(running).await;
    let review = "doc.bridge.seat.worker.review.demo.12";
    let other = "req-0205-aaaa";
    w.amend(PLAYED_HOST, review, |d| d["asks"] = json!([build(other)]))
        .await;
    w.roles.answer(2, alone(H1));
    w.roles.answers(quiet());
    // The implementor's answer alone does not free the tree.
    let ours = w.built(&worker("impl"), "ours", ASK).await;
    let running = w.start().await;
    w.beats(2).await;
    assert_eq!(w.roles.runs().len(), 1);
    let theirs = w.built(&worker("review"), "theirs", other).await;
    w.h.ack(&ours).await;
    w.h.ack(&theirs).await;
    let notes = notes_of(&w.roles.runs()[1..]);
    assert_eq!(notes.len(), 3, "{notes:?}");
    assert_eq!(notes[0], Value::Null);
    // No turn began before the one before it had ended.
    let phases: Vec<_> =
        w.h.events("evt.bridge.turn")
            .iter()
            .filter(|t| t.body["phase"] != "round-end-done")
            .map(|t| t.body["phase"].clone())
            .collect();
    assert_eq!(
        phases,
        [
            "started", "failed", "ended", "started", "ended", "started", "ended"
        ]
    );
    running.stop().await.unwrap();
    w.check();
}

/// Hold the write that saves the first turn's preparation: the second write
/// of the document after its note is sent.
async fn hold_the_save(w: &W, point: &str, note: &str) -> hgl_ai_kit::hub::memory::Gate {
    let begins = w.h.p.hub.gate(&format!("{point}:{DOC}"));
    let saves = w.h.p.hub.gate(&format!("{point}:{DOC}"));
    w.assign(note).await;
    begins.reached().await;
    begins.open();
    saves.reached().await;
    saves
}

/// A bind over the first writer, on either side of the write that saves what
/// it prepared. Before it nothing is owed; after it the pair is a writer's at
/// the saved binding and head, whose head the next writer's push covers. No
/// model runs in either (cmd.bridge.prepared.v1, displacement).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bind_over_a_writer_on_either_side_of_its_preparation() {
    for saved in [false, true] {
        let mut w = W::new().await;
        let running = w.start().await;
        let (second, theirs) = w.second().await;
        w.bind("impl", 1).await;
        let point = if saved { "wrote" } else { "put" };
        let save = hold_the_save(&w, point, "first").await;
        let mut over = there("impl", 2);
        over["over"] = json!(true);
        let reply = w.ask(over).await;
        assert_eq!(reply["state"], "done", "{reply}");
        save.open();
        let doc = w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
        let reply = w.roles.reply(1);
        if saved {
            assert!(reply["error"].is_string(), "{reply}");
        } else {
            assert_eq!(reply["refused"]["code"], "displaced", "{reply}");
        }
        let row = &doc["turns"][0];
        assert_eq!(row["body"]["outcome"], "displaced");
        let start = w.turns("started").remove(0).body;
        assert_eq!(start["id"], row["body"]["id"]);
        for half in [&start, &row["body"]] {
            assert_eq!(half["binding"], 1);
            assert_eq!(half["host"], PLAYED_HOST);
            assert_eq!(half["can_write"], saved);
            assert_eq!(half.get("start_head"), saved.then(|| json!(H0)).as_ref());
        }
        assert_eq!(row["owed"]["committed"].is_string(), saved, "{row:#}");
        assert_eq!(doc["bindings"][1].get("left_work").is_some(), saved);
        // The next writer starts where that one did, and its push covers it.
        let next = w.assign("next").await;
        w.h.ack(&next).await;
        assert_eq!(theirs.runs().len(), 1);
        let done = w.turns("round-end-done");
        assert_eq!(done.len(), usize::from(saved));
        for done in done {
            assert_eq!(done.body["from_turn"], row["id"]);
            assert_eq!(done.body["end_head"], H0);
            assert_eq!(done.body["binding"], 1);
        }
        assert_eq!(w.roles.runs().len(), 1);
        running.stop().await.unwrap();
        second.stop().await.unwrap();
        w.check();
    }
}

/// The bridge stops around the write that saves a preparation. Before it,
/// the turn did nothing. After it the start was not stated yet: the next
/// bridge states it as saved, and the round end runs first.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_on_either_side_of_a_preparation() {
    for saved in [false, true] {
        let mut w = W::new().await;
        let running = w.start().await;
        w.bind("impl", 1).await;
        let point = if saved { "wrote" } else { "put" };
        let save = hold_the_save(&w, point, "cut").await;
        running.stop().await.unwrap();
        save.open();
        let doc = w.h.doc(DOC).await;
        assert_eq!(doc["turn"]["prepared"].is_object(), saved);
        assert!(w.turns("started").is_empty());
        w.roles.answer(2, alone(H0));
        let running = w.start().await;
        let ends = if saved { 2 } else { 1 };
        let doc = w
            .until(DOC, |d| {
                d["turns"]
                    .as_array()
                    .is_some_and(|t| t.len() == ends && t.iter().all(|t| t["published"] == true))
            })
            .await;
        let start = w.turns("started").remove(0).body;
        let end = &doc["turns"][0];
        for half in [&start, &end["body"]] {
            assert_eq!(half["can_write"], saved);
            assert_eq!(half["family"].is_string(), saved);
            assert_eq!(half.get("start_head"), saved.then(|| json!(H0)).as_ref());
        }
        assert_eq!(end["body"]["ending"]["kind"], "restart");
        if saved {
            // The turn may have written: its tree is owed, and is paid.
            assert_eq!(w.roles.runs()[1]["owed"]["turn"], end["id"]);
            assert_eq!(w.turns("round-end-done")[0].body["end_head"], H0);
        } else {
            assert!(end.get("owed").is_none(), "{end:#}");
            assert_eq!(w.roles.runs().len(), 1);
        }
        assert_eq!(w.turns("started").len(), 1);
        running.stop().await.unwrap();
        w.check();
    }
}

/// The commit that a recovery makes is the debt's, though its push is
/// refused: the repair writer is told of it, starts there and owns what
/// follows, and its push of later work states the debt done once, at that
/// commit (architect, #2489 comment 107420).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_repair_writer_starts_at_the_checkpoint_and_its_push_covers_it() {
    for cut in [false, true] {
        let mut w = W::new().await;
        let running = w.start().await;
        w.bind("impl", 1).await;
        // Refused before its commit: nothing is fixed.
        w.roles.answer(
            1,
            failed(json!({"round_end":{"head":"START_HEAD","pushed":false,
                "refusal":"hook declined","commits":[]},
                "run":{"session":"model-a-[impl-demo#12]","result_ok":true}})),
        );
        // The run alone commits, lists no commit and is refused.
        let mut lost = paid(H2, false);
        lost["commits"] = json!([]);
        w.roles.answer(2, failed(json!({"owed_end":lost})));
        // The repair writer finds it refused still, and goes on.
        let mut repair = wrote(H3);
        repair["owed_end"] = lost;
        w.roles.answer(3, repair);
        w.roles.hold(3);
        w.assign("owing").await;
        w.until(DOC, |d| d["turns"][1]["published"] == true).await;
        w.assign("repair").await;
        let doc = w.until(DOC, |d| d["turn"]["prepared"].is_object()).await;
        let owing = &doc["turns"][0];
        assert_eq!(owing["owed"]["committed"], H2);
        assert!(owing["owed"].get("done").is_none());
        assert_eq!(doc["handoff"]["turn"], owing["body"]["id"]);
        w.h.p
            .hub
            .until(|hub| messages(hub, "evt.bridge.turn").len() == 4)
            .await;
        let request = &w.roles.runs()[2];
        assert_eq!(request["owed"]["turn"], owing["id"]);
        assert_eq!(request["owed"]["committed"], H2);
        let start = w.turns("started").pop().unwrap().body;
        assert_eq!(start["can_write"], true);
        assert_eq!(start["start_head"], H2);
        assert_eq!(start["from_turn"], owing["id"]);
        assert!(w.turns("round-end-done").is_empty());
        let mut running = running;
        if cut {
            // Cut there, both are owed. The run alone pushes what the writer
            // left, which stands on the first.
            running.stop().await.unwrap();
            w.roles.answer(4, alone(H3));
            running = w.start().await;
        } else {
            w.end_turn(&start["id"]).await;
        }
        let row = usize::from(cut) + 3;
        let doc = w
            .until(DOC, |d| {
                d["turns"][row - 1]["published"] == true
                    && d["turns"][0]["owed"]["done"]["published"] == true
            })
            .await;
        let done = w.turns("round-end-done");
        assert_eq!(done.len(), 1 + usize::from(cut));
        let first = done.iter().find(|d| d.body["from_turn"] == owing["id"]);
        assert_eq!(first.unwrap().body["end_head"], H2);
        let end = &doc["turns"][2];
        assert_eq!(end["body"]["start_head"], H2);
        if cut {
            assert_eq!(end["owed"]["done"]["body"]["end_head"], H3);
        } else {
            assert_eq!(end["body"]["end_head"], H3);
            assert_eq!(end["body"]["forge_has"], true);
        }
        running.stop().await.unwrap();
        w.check();
    }
}

/// A command that says it acted, and never prepared, is a crash: nothing it
/// says of its work is stated, and none of its notes goes out.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_turn_that_acts_without_preparing_is_a_crash_that_states_no_work() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.stops(1);
    let mut acted = wrote(H1);
    acted["messages"] = json!([{"kind":"evt.roles.done","body":{"text":"done"}}]);
    w.roles.answer(1, acted);
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let end = &w.turns("failed")[0].body;
    assert_eq!(end["ending"]["kind"], "crashed");
    assert_eq!(end["error"], "the turn acted without preparing");
    for half in [&w.turns("started")[0].body, end] {
        assert_eq!(half["can_write"], false);
        assert!(half["family"].is_null());
        assert!(half.get("end_head").is_none() && half.get("forge_has").is_none());
    }
    assert!(w.h.events("evt.roles.done").is_empty());
    let doc = w.h.doc(DOC).await;
    assert!(doc["turns"][0].get("owed").is_none());
    assert!(doc["bindings"][0].get("session").is_none());
    assert_eq!(doc["bindings"][0]["proven"], false);
    running.stop().await.unwrap();
    w.check();
}

/// A close run again prepares as any turn, and its start names no note: the
/// closure is the first turn's. Cut after that, it ends, and the close waits
/// to run once more.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_close_run_again_that_a_restart_cuts_ends_and_runs_once_more() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.roles.answer(
        2,
        json!({"outcome":"busy","why":"in-use","place_removed":false,"messages":[]}),
    );
    w.roles
        .answers(json!({"outcome":"clean","messages":[],"place_removed":true}));
    w.roles.hold(3);
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.h.ack(&landed).await;
    let again = |hub: &MemoryHub| {
        let turns = messages(hub, "evt.bridge.turn");
        let started = |t: &&Message| t.body["phase"] == "started";
        turns.iter().filter(started).nth(2).map(|t| t.body.clone())
    };
    w.until(DOC, |d| d["closing"].is_object()).await;
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.until(|hub| again(hub).is_some()).await;
    let start = again(&w.h.p.hub).unwrap();
    assert_eq!(start["notes"], json!([]));
    assert_eq!(start["can_write"], false);
    assert!(start["family"].is_null() && start.get("start_head").is_none());
    running.stop().await.unwrap();
    let running = w.start().await;
    let doc = w.until(DOC, |d| d["turns"][2]["published"] == true).await;
    assert_eq!(doc["turns"][2]["body"]["id"], start["id"]);
    assert_eq!(doc["turns"][2]["body"]["ending"]["kind"], "restart");
    assert_eq!(doc["closing"]["note"], "landed");
    assert!(doc.get("ended").is_none());
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.until(DOC, |d| d.get("ended").is_some()).await;
    assert_eq!(w.roles.runs().len(), 4);
    running.stop().await.unwrap();
    w.check();
}

/// Notes that an earlier bridge was given and did not settle come again later
/// than new ones (#2538). Until they have, only a reply passes.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn notes_given_before_a_restart_keep_their_order_and_a_reply_passes_them() {
    use futures::StreamExt;
    use hgl_ai_kit::Hub;
    use sha2::{Digest, Sha256};
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    running.stop().await.unwrap();
    w.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([build(ASK)]))
        .await;
    let old = w.assign("old").await;
    // As the stopped bridge's inbox had it: given, and to come again later.
    let hub = w.h.p.hub.connect(&format!("bridge.{PLAYED_HOST}"));
    let durable = format!("seat-{:x}", Sha256::digest("worker.impl.demo.12"));
    let mut inbox = hub.note_inbox(&durable, &worker("impl")).await.unwrap();
    let given = inbox.deliveries.next().await.unwrap().unwrap();
    let later = std::time::Duration::from_secs(60);
    given.nak(later).await.unwrap();
    drop(inbox);
    w.assign("new").await;
    let running = w.start().await;
    w.built(&worker("impl"), "built", ASK).await;
    let ended = |n: usize| {
        move |hub: &MemoryHub| {
            let turns = messages(hub, "evt.bridge.turn");
            let noted = turns
                .iter()
                .filter(|t| t.body["notes"][0]["id"].is_string());
            noted.filter(|t| t.body["phase"] != "started").count() == n
        }
    };
    w.h.until(ended(1)).await;
    assert_eq!(notes_of(&w.roles.runs()), [json!("built")]);
    w.h.p
        .clock
        .advance(chrono::Duration::from_std(later).unwrap());
    w.h.until(ended(3)).await;
    assert_eq!(
        notes_of(&w.roles.runs()),
        ["built", "old", "new"].map(|id| json!(id))
    );
    w.acked_by(&old, 1).await;
    running.stop().await.unwrap();
    w.check();
}

/// The hub gives a note that waits again, as after a beat that came late. The new
/// handle takes the old one's place, which gives nothing back, and the reply behind
/// the note goes on.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_waiting_note_that_is_given_again_is_given_no_third_time() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    running.stop().await.unwrap();
    w.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([build(ASK)]))
        .await;
    let running = w.start().await;
    let held = w.assign("held").await;
    let taken = |hub: &MemoryHub| {
        let notes = messages(hub, "evt.bridge.note");
        notes.iter().any(|m| m.body["note"] == "held")
    };
    w.h.p.hub.until(taken).await;
    // The worker's own inbox, not the host's for late notes of every worker.
    let mut readers = w.h.p.hub.note_readers("bridge").into_iter();
    let inbox = readers.find(|r| r.filters.iter().any(|f| f.contains(".impl.")));
    let inbox = inbox.unwrap();
    let given = |hub: &MemoryHub| hub.given(&inbox, &held);
    assert_eq!(given(&w.h.p.hub), 1);
    w.h.p.hub.redeliver(&held);
    w.h.p.hub.until(|hub| given(hub) == 2).await;
    let built = w.built(&worker("impl"), "built", ASK).await;
    w.h.ack(&built).await;
    w.h.ack(&held).await;
    assert_eq!(given(&w.h.p.hub), 2);
    assert_eq!(notes_of(&w.roles.runs()), ["built", "held"]);
    running.stop().await.unwrap();
    w.check();
}

/// A served stop returns what the bridge holds, so that the next start is
/// given each note at once, not when its acknowledgement wait ends.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_stop_returns_every_held_note() {
    let w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    running.stop().await.unwrap();
    w.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([build(ASK)]))
        .await;
    let held = [w.assign("one").await, w.assign("two").await];
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let hub = std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{PLAYED_HOST}")));
    let stop_on = async { stopped.await.unwrap() };
    let at = w.h.p.clock.now();
    let served = tokio::spawn(Bridge::serve(hub, w.h.opts.clone(), at, None, stop_on));
    w.h.p
        .hub
        .until(|hub| {
            let taken = messages(hub, "evt.bridge.note");
            ["one", "two"]
                .iter()
                .all(|id| taken.iter().any(|m| m.body["note"] == *id))
        })
        .await;
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
    let returned = Ev::Nak(std::time::Duration::from_secs(1));
    for place in &held {
        let events = w.h.p.hub.events(place);
        assert!(events.contains(&returned), "{place}: {events:?}");
        assert!(!events.contains(&Ev::Ack), "{place}: {events:?}");
    }
    assert!(w.roles.runs().is_empty());
}

/// A worker's unpublished end and round-end-done that an earlier bridge already published
/// as v2 are not published a second time as v3 after a restart.
#[tokio::test(start_paused = true)]
async fn a_workers_v2_end_and_round_end_done_are_not_published_again_as_v3() {
    for prior in [None, Some(2), Some(3)] {
        let mut w = W::new().await;
        let hub = w.h.p.connect(&w.h.p.identity("bridge"));
        let id = format!("20261219T120000Z-{PLAYED_HOST}-impl-demo-12-1-1");
        let seat = json!(worker("impl"));
        let task = json!({"repo":"demo","issue":12});
        let end = json!({"phase":"failed","id":id,"host":PLAYED_HOST,"seat":seat,
            "role":"implementor","task":task,"binding":1,"family":"gpt","model":"model-a",
            "runtime":"codex","account":"login","can_write":true,"start_head":H0,"end_head":H1,
            "forge_has":false,"owed_host":PLAYED_HOST,"notes":[{"id":"work"}],
            "started_at":"20261219T120000Z","ended_at":"20261219T120100Z","duration_ms":60000,
            "outcome":"failed","ending":{"kind":"crashed","why":"push refused"}});
        let done = json!({"phase":"round-end-done","id":id,"host":PLAYED_HOST,"seat":seat,
            "task":task,"binding":1,"family":"gpt","end_head":H1,"forge_has":true,
            "from_turn":"evt-end"});
        let doc = json!({"seat":seat,"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
                "level":"task-only","proven":true,"step":"seeded"}],
            "turns":[{"id":"evt-end","body":end,"model_ran":true,"published":false,
                "owed":{"host":PLAYED_HOST,"committed":H1,
                    "done":{"id":"evt-done","body":done,"published":false}}}]});
        hub.doc_create(DOC, doc).await.unwrap();
        if let Some(v) = prior {
            for (event_id, body) in [("evt-end", &end), ("evt-done", &done)] {
                let draft = Draft::new("evt.bridge.turn", body.clone())
                    .v(v)
                    .id(event_id);
                hub.publish(draft).await.unwrap();
            }
        }
        let running = w.start().await;
        let published = |d: &Value| {
            let t = &d["turns"][0];
            t["published"] == true && t["owed"]["done"]["published"] == true
        };
        w.until(DOC, published).await;
        running.stop().await.unwrap();

        let running = w.start().await;
        w.beats(1).await;
        let events = w.h.events("evt.bridge.turn");
        assert_eq!(events.len(), 2, "{prior:?}");
        for event in &events {
            assert_eq!(event.env.v, prior.unwrap_or(3), "{prior:?}");
        }
        running.stop().await.unwrap();
        w.check();
    }
}

/// A `refused` ending from `roles` is published once as a v3 end with the provider's
/// message and kept in the seat's record, including across a restart between deciding and
/// publishing.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_refused_ending_is_published_once_as_v3_and_kept_in_the_seat_record() {
    let why = "provider refused: content policy";
    let ending = json!({"kind":"refused","why":why});
    let mut w = W::new().await;
    let failure = json!({"turn_id":"TURN_ID","why":why,"ending":ending});
    let answer = json!({"outcome":"failed","messages":[],"failure":failure,
        "round_end":{"head":"START_HEAD","branch":"task","pushed":true,"commits":[]}});
    w.roles.answers(answer);
    let running = w.start().await;
    w.bind("impl", 1).await;
    // The start goes out; the first publish of the end fails before the bridge stops.
    w.h.p.hub.cut("evt.bridge.turn", 1);
    let place = w.assign("refused").await;
    let decided = |d: &Value| d.get("turn").is_none() && d["turns"][0]["published"] == false;
    let doc = w.until(DOC, decided).await;
    let row = doc["turns"][0].clone();
    assert_eq!(row["body"]["ending"], ending);
    assert_eq!(row["body"]["error"], why);
    running.stop().await.unwrap();
    assert!(w.turns("failed").is_empty());

    let running = w.start().await;
    w.h.ack(&place).await;
    let doc = w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    assert_eq!(doc["turns"][0]["body"]["ending"], ending);
    assert_eq!(w.roles.runs().len(), 1);
    let starts = w.turns("started");
    let failed = w.turns("failed");
    assert_eq!((starts.len(), failed.len()), (1, 1));
    assert_eq!((starts[0].env.v, failed[0].env.v), (3, 3));
    assert_eq!(failed[0].env.id, row["id"]);
    assert_eq!(failed[0].body["ending"], ending);
    assert_eq!(failed[0].body["error"], why);
    running.stop().await.unwrap();
    w.check();
}
/// Review turns targeting two PRs that share the same head stamp each admitted
/// note's `about.repo`, `about.issue`, and `about.pr` onto both `started` and
/// `ended` `evt.bridge.turn` envelopes, including across a restart before the
/// end is published.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn review_turns_stamp_admitted_about_pr_across_restart_for_shared_head_prs() {
    const REVIEW: &str = "doc.bridge.seat.worker.review.demo.12";
    let mut w = W::new().await;
    w.roles.answers(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-a-[review-demo#12]","result_ok":true}}));
    let running = w.start().await;
    w.bind("review", 1).await;
    // Let started go out; cut the first publish of ended before stopping.
    w.h.p.hub.cut("evt.bridge.turn", 1);
    let hub = w.h.p.connect("coordinator");
    let review_note = |id: &str, pr: u64| {
        let body = json!({"text":format!("Review PR {pr}."),"review":{"round":1}});
        Draft::new("note.review", body).id(id).about(kit::About {
            repo: Some("demo".into()),
            issue: Some(12),
            pr: Some(pr),
            head: Some(H1.into()),
            ..Default::default()
        })
    };
    let first = hub
        .send_note_to(&worker("review"), review_note("look-40", 40))
        .await
        .unwrap()
        .place;
    let decided = |d: &Value| d.get("turn").is_none() && d["turns"][0]["published"] == false;
    let doc = w.until(REVIEW, decided).await;
    let expected_40 = kit::About {
        repo: Some("demo".into()),
        issue: Some(12),
        pr: Some(40),
        ..Default::default()
    };
    assert_eq!(doc["turns"][0]["about"], json!(expected_40));
    running.stop().await.unwrap();
    assert!(w.turns("ended").is_empty());

    let running = w.start().await;
    w.h.ack(&first).await;
    let published = |d: &Value| d["turns"][0]["published"] == true;
    w.until(REVIEW, published).await;
    let second = hub
        .send_note_to(&worker("review"), review_note("look-41", 41))
        .await
        .unwrap()
        .place;
    w.h.ack(&second).await;
    let both = |d: &Value| {
        d["turns"]
            .as_array()
            .is_some_and(|t| t.len() == 2 && t[1]["published"] == true)
    };
    w.until(REVIEW, both).await;

    let expected_41 = kit::About {
        repo: Some("demo".into()),
        issue: Some(12),
        pr: Some(41),
        ..Default::default()
    };
    let starts = w.turns("started");
    let ended = w.turns("ended");
    assert_eq!((starts.len(), ended.len()), (2, 2));
    assert_eq!(starts[0].env.about.as_ref(), Some(&expected_40));
    assert_eq!(ended[0].env.about.as_ref(), Some(&expected_40));
    assert_eq!(starts[1].env.about.as_ref(), Some(&expected_41));
    assert_eq!(ended[1].env.about.as_ref(), Some(&expected_41));
    running.stop().await.unwrap();
    w.check();
}

/// Waiting on a turn's reply pipe fails at once when the turn's command cannot start,
/// instead of blocking on a FIFO with no writer (hgl-ai#5183).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
#[should_panic(expected = "the turn's command did not start")]
async fn waiting_on_a_reply_pipe_fails_when_the_command_does_not_start() {
    let mut w = W::new().await;
    w.h.opts.roles = w.h.opts.data_dir.join("absent");
    let _running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    w.roles.pipes_reply(1);
    w.assign("long").await;
    w.roles.replied(&w.h.p.hub, 1).await;
}

/// Releasing a turn's gate fails at once when the turn's command cannot start,
/// even when the gate wait is already pending before the failed spawn runs (hgl-ai#5183).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
#[should_panic(expected = "the turn's command did not start")]
async fn releasing_a_gate_fails_when_the_command_does_not_start() {
    let mut w = W::new().await;
    w.h.opts.roles = w.h.opts.data_dir.join("absent");
    let _running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.gate(1);
    let admit = w.h.p.hub.gate(&format!("put:{DOC}"));
    w.assign("gated").await;
    admit.reached().await;
    let mut releasing = std::pin::pin!(w.roles.release(&w.h.p.hub, 1));
    tokio::select! {
        biased;
        () = &mut releasing => panic!("release returned before the turn spawned"),
        () = std::future::ready(()) => {}
    }
    admit.open();
    releasing.await;
}
