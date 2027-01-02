#![cfg(feature = "integration")]
//! The built program on a live hub with the contracts' rights: it starts from
//! the host file that install writes, answers health and serves one bound
//! worker. Scripts play `roles` and the seat adaptor. Paths are from the unit's
//! own directory, which a packed test has too (pack.sh).
use futures::StreamExt;
use hgl_ai_kit::{
    About, Answer, Clock, Deliveries, Draft, Hub, Message, Place, UtcClock,
    hub::{
        EventStep, Seat,
        nats::{MAX_DOC_BYTES, NatsHub},
    },
    testing::{
        hub_process::{HubOptions, OwnedDir, TestHub},
        layout::{LaidOut, Layout},
    },
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::Arc,
};

const HOST: &str = "host-a";
/// Where a worker is bound over a turn that runs on [`HOST`].
const OTHER: &str = "host-b";
const DOC: &str = "doc.bridge.seat.worker.impl.demo.12";
const DESK: &str = "doc.bridge.seat.control.desk";
/// The builder and the tester of the host `build-a`, as the hub knows them.
const BUILDER: &str = "builder.build-a";
const TESTER: &str = "tester.build-a";
/// The build that the note `asks` makes the worker ask for, and its head.
const BUILD: &str = "20261217-000000-aaaaaa";
/// The release tests of that build, where the note `ships` asked for it.
const RUN: &str = "20261217-000000-bbbbbb";
const HEAD: &str = "4f1c0b9a7e2d5c3b8a6f0e1d2c3b4a5968778695";

/// Keeps its request, says what it may do as roles does, and answers.
const ROLES: &str = r#"#!/usr/bin/env bash
request=$(cat "$3")
[[ $request =~ '"turn_id":"'([^'"']*) ]] && turn=${BASH_REMATCH[1]}
[[ $request =~ '"binding":{'[^}]*'"number":'([0-9]+) ]] && number=${BASH_REMATCH[1]}
# A capped command that outlived its role, as after a kill of the bridge, is ended before the
# next turn of its task prepares. This plays the run lock of roles, whose own tests have the
# real one. The command is an earlier run of this script, and its end of the pipe closes as
# that process has gone.
if [[ $request =~ '"notes":[{'.*'"id":"'(capped|over)-([0-9]+)'"' ]] && [ -f "DIR/run.${BASH_REMATCH[2]}" ]; then
  issue=${BASH_REMATCH[2]}
  exec 5< "DIR/lives.$issue"
  kill -9 "$(cat "DIR/run.$issue")"
  read -r _ <&5
  exec 5<&-
  rm "DIR/run.$issue"
  echo "$issue" >> "DIR/left"
fi
session='"new"'
if [[ $request == *'"kind":"note.closed"'* ]]; then session='"none"'
elif [[ $request =~ '"binding":{'[^}]*'"session":' ]]; then session='"resume"'; fi
# A control seat's own turn has no binding to prepare under.
if [ "$5" = --prepared-v1 ]; then
exec 3<> "/dev/tcp/${HGL_AI_NOTE_ENDPOINT/://}"
echo "{\"token\":\"$HGL_AI_NOTE_TOKEN\",\"prepared\":{\"turn_id\":\"$turn\",\"binding\":$number,\"writes\":false,\"start_head\":null,\"session\":$session}}" >&3
IFS= read -r reply <&3
exec 3>&-
[[ $reply == '{"accepted":'* ]] || exit 1
fi
echo "$session" >> "DIR/sessions"
echo "$request" >> "DIR/requests"
# The test hears that it was accepted and has written its request.
if [[ $request =~ '"notes":[{'.*'"id":"gated' ]] && [ -p "DIR/gated" ]; then
  host_var="HGL_AI_HO""ST_FILE"
  ls -i "${!host_var}" > "DIR/turn-host-ino-before" 2>/dev/null || true
  echo "$turn" > "DIR/gated"
  rm "DIR/gated"
fi
if [[ $request =~ '"notes":[{'.*'"id":"'(capped|over)-([0-9]+)'"' ]]; then
  issue=${BASH_REMATCH[2]}
  if [ "${BASH_REMATCH[1]}" = capped ]; then
    # Open for as long as this process lives.
    exec 4<> "DIR/lives.$issue"
    echo $$ > "DIR/run.$issue"
    echo "$turn" > "DIR/at.$issue"
    read -r _ < "DIR/go.$issue"
    rm "DIR/run.$issue"
  fi
fi
# The test says when this one ends.
if [[ $request =~ '"notes":[{'.*'"id":"'(own-)?'gated' ]]; then read -r _ < "DIR/go"; fi
if [ "$session" = '"none"' ]; then
  echo '{"outcome":"clean","messages":[]}'
elif [[ $request =~ '"notes":[{'.*'"id":"own-' ]]; then
  printf '{"outcome":"clean","messages":[],"record":{"phase":"ended","id":"%s","host":"HOST","seat":{"kind":"control","name":"desk"},"family":"gpt","can_write":false,"notes":[],"started_at":"20261217T000000Z","ended_at":"20261217T000001Z","duration_ms":1000,"outcome":"clean","thinking":{"kind":"full","runtime":"codex","text":"%0300000d"}}}\n' "$turn" 0
elif [[ $request =~ '"notes":[{'.*'"id":"gated-receipt"' ]]; then
  host_var="HGL_AI_HO""ST_FILE"
  ls -i "${!host_var}" > "DIR/turn-host-ino-after" || exit 1
  cmp -s "DIR/turn-host-ino-before" "DIR/turn-host-ino-after" || exit 1
  cat "${!host_var}" > "DIR/turn-host" || exit 1
  cat "DIR/logins/login/sessions/worker.review.demo.12.$number/auth.json" > "DIR/turn-login" || exit 1
  echo '{"outcome":"clean","messages":[{"kind":"evt.roles.receipt","about":{"repo":"demo","pr":41,"head":"HEAD_SHA"},"body":{"repo":"demo","batch":1,"tip":"HEAD_SHA","main":"HEAD_SHA","members":[{"pr":41,"head":"HEAD_SHA","verdict":"clean","evidence":"Read whole."}],"reviewer":"seat-r","family":"gpt","model":"model-a"}}],"run":{"session":"saved-session","result_ok":true}}'
elif [[ $request =~ '"notes":[{'.*'"id":"asks"' ]]; then
  echo '{"outcome":"clean","messages":[{"kind":"req.builder.run","about":{"repo":"demo","issue":12},"body":{"id":"BUILD","repo":"demo","issue":12,"head":"HEAD_SHA","purpose":"iterate","unit":"demo"}}],"run":{"session":"saved-session","result_ok":true}}'
elif [[ $request =~ '"notes":[{'.*'"id":"ships"' ]]; then
  echo '{"outcome":"clean","messages":[{"kind":"req.builder.run","body":{"id":"BUILD","repo":"demo","issue":12,"head":"HEAD_SHA","purpose":"ready","unit":"demo","test":{"release":true}}}],"run":{"session":"saved-session","result_ok":true}}'
elif [[ $request =~ '"notes":[{'.*'"id":"passed"' ]]; then
  echo '{"outcome":"clean","messages":[{"kind":"evt.roles.ready","about":{"head":"HEAD_SHA"},"body":{"text":"[gpt] Ready for demo#12."}}],"run":{"session":"saved-session","result_ok":true}}'
else
  echo '{"outcome":"clean","messages":[],"run":{"session":"saved-session","result_ok":true}}'
fi
"#;

/// Found by its name on the program's PATH, as install lays it out. It is
/// signed out once the file `signed-out` is there.
const ADAPTOR: &str = r#"#!/usr/bin/env bash
case "$1" in
describe) echo '{"runtime":"codex","version":"1.0","login_dir":{"available":true,"how":"env","name":"CODEX_HOME"},"proven":[]}' ;;
usage)
  if [ -f "DIR/signed-out" ]; then
    echo '{"error":"private words","code":"not-signed-in"}'
    exit 1
  fi
  now=$(date -u +%Y%m%dT%H%M%SZ)
  acct="7a3c9e1b2d44"
  if [ -f "DIR/fingerprint.$3" ]; then acct=$(cat "DIR/fingerprint.$3"); fi
  echo '{"runtime":"codex","account":"'"$acct"'","host":"HOST","login":"'"$3"'","observed_at":"'"$now"'","collected_at":"'"$now"'","source_age_s":0,"buckets":[{"scope":"all","window":"5h","used_pct":12.5}]}' ;;
*)
  echo "$1" >> "DIR/adaptor"
  echo '{"forgotten":true}' ;;
esac
"#;

/// The front, as the bridge finds it on the PATH: `tree list` of a host with one
/// tree. With the sizes it waits while the pipe `trees` is there and not written to, and
/// without them while the pipe `users` is. The file `user` has the user of the tree, whom
/// `tree free` names to any other. The pipe `freed` is given each free of that user.
const FRONT: &str = r#"#!/usr/bin/env bash
if [ "$1 $2 $3" = "tree free --request" ]; then
  request=$(cat "$4")
  if [ -f "DIR/user" ]; then
    user=$(cat "DIR/user")
    [[ $user =~ '"turn":"'([^'"']*) ]]
    if [[ $request != *"${BASH_REMATCH[1]}"* ]]; then
      echo '{"code":"in-use","error":"another has it","holder":'"$user"'}'
      exit 1
    fi
    rm "DIR/user"
  fi
  if [ -p "DIR/freed" ]; then printf '%s' "$request" > "DIR/freed"; fi
  key="HOST=demo=12"
  [[ $request =~ '"key":"'([^'"']*) ]] && key=${BASH_REMATCH[1]}
  printf '{"key":"%s","freed":true}\n' "$key"
  exit
fi
case "$*" in
"tree list --local --no-size --json")
  if [ -p "DIR/users" ]; then read -r _ < "DIR/users"; fi
  sizes= ;;
"tree list --local --json")
  if [ -p "DIR/trees" ]; then read -r _ < "DIR/trees"; fi
  sizes='"size_bytes":912,"build_bytes":null,' ;;
*) exit 2 ;;
esac
user=
if [ -f "DIR/user" ]; then user="\"user\":$(cat "DIR/user"),"; fi
echo '[{'"$user"'"host":"HOST","key":"HOST=demo=12","kind":"task","task":{"repo":"demo","issue":12},"path":"DIR/work/demo-12","branch":null,"created_at":"20261217T000000Z",'"$sizes"'"age_secs":60}]'
"#;

/// The pack's program, one level above this test, else the one that Cargo
/// names as it runs the test (pack.sh).
fn program() -> PathBuf {
    let test = std::env::current_exe().unwrap();
    let packed = test.ancestors().nth(2).unwrap().join("hgl-ai-bridge");
    if packed.exists() {
        return packed;
    }
    std::env::var_os("CARGO_BIN_EXE_hgl-ai-bridge")
        .expect("no program beside this test, and none named by Cargo")
        .into()
}

struct Program(Child);

impl Program {
    fn start(rig: &Rig) -> Self {
        Self(
            rig.command()
                .spawn()
                .unwrap_or_else(|e| panic!("the program: {e}")),
        )
    }

    fn stop(self) -> ExitStatus {
        self.term();
        self.ended()
    }

    /// Tell it to stop. Its running turns go on.
    fn term(&self) {
        let pid = i32::try_from(self.0.id()).unwrap();
        // SAFETY: the child is not reaped yet, so the pid is still its own.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    }

    fn ended(mut self) -> ExitStatus {
        self.0.wait().unwrap()
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const STORE_LIMIT: u64 = 1 << 30;

/// A hub and the address of its monitor port, which the server chose.
fn monitored(dir: &Path) -> (TestHub, String) {
    let conf = format!(
        "host: 127.0.0.1\nport: -1\nhttp: \"127.0.0.1:-1\"\n\
         jetstream {{\n  store_dir: \"{}\"\n  max_file_store: {STORE_LIMIT}\n}}\n",
        dir.join("store").display()
    );
    let hub = HubOptions::conf(conf).dir(dir).start();
    let log = fs::read_to_string(hub.ports_dir().join("nats-server.stderr")).unwrap();
    let at = log.lines().find_map(|l| {
        Some(
            l.split_once("Starting http monitor on ")?
                .1
                .trim()
                .to_owned(),
        )
    });
    (hub, at.unwrap_or_else(|| panic!("no monitor port: {log}")))
}

struct Rig {
    live: LaidOut,
    /// A hub with a monitor port, which that of `live` has not.
    _monitored: TestHub,
    dir: OwnedDir,
    coordinator: NatsHub,
    operator: NatsHub,
}

impl Rig {
    async fn new() -> Self {
        let dir = OwnedDir::new("bridge").unwrap();
        // The program judges a sender by the contracts built into it (#4603).
        let layout = Layout::built().unwrap();
        let bridge = format!("bridge.{HOST}");
        let other = format!("bridge.{OTHER}");
        let units = [
            BUILDER,
            "coordinator",
            "operator",
            "rules",
            "state",
            TESTER,
            &bridge,
            &other,
        ];
        let live = LaidOut::start(&layout, &units).await;
        let connect = async |unit: &str| live.connect(unit, Arc::new(UtcClock)).await.unwrap();
        let rules = json!({"accounts":{"login":{"host":HOST,"user":user(),"runtime":"codex"}},
            "models":{"model-a":{"family":"gpt"}},"seat":[],"dispatch_hold":{"holds":[]},
            "mix":[{"role":"impl","class":"standard",
                "models":[{"model":"model-a","accounts":["login"]}]}]});
        let hub = connect("rules").await;
        hub.doc_create("doc.rules.rules", rules).await.unwrap();
        let thread = json!({"repo":"demo","issue":12,"parts":1,"comments":[],
            "issue_text":{"title":"Fix drain","author":"owner"},
            "folded":{"place":1,"id":"issue-12"}});
        let hub = connect("state").await;
        hub.doc_create("doc.state.thread.demo.12", thread)
            .await
            .unwrap();

        let at = dir.path().to_str().unwrap().to_owned();
        fs::create_dir(dir.path().join("bin")).unwrap();
        for (name, text) in [("roles", ROLES), ("seat-codex", ADAPTOR), ("hgl-ai", FRONT)] {
            let file = dir.path().join("bin").join(name);
            let text = text.replace("DIR", &at).replace("HOST", HOST);
            let text = text.replace("BUILD", BUILD).replace("HEAD_SHA", HEAD);
            fs::write(&file, text).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(dir.path().join("key"), live.credential(&bridge).render()).unwrap();
        let (monitored, monitor) = monitored(&dir.path().join("monitored"));
        let file = format!(
            "[bridge]\nhost = '{HOST}'\nroles = '{at}/bin/roles'\ndata_dir = '{at}/bridge'\n\
             contracts = '{at}/contracts'\n[bridge.hub]\nurl = '{}'\ncredential = '{at}/key'\n\
             [bridge.logins.login]\nuser = '{}'\nruntime = 'codex'\nlogin_dir = true\n\
             [tree]\nwork_root = '{at}/work'\n\
             [load]\nvolumes = [{{ name = 'system', path = '/' }}]\n\
             [hub_store]\nmonitor = '{monitor}'\nwarn_percent = 60\nfail_percent = 85\n\
             [install]\nbase = '{at}'\n[seat-codex]\nhost = '{HOST}'\n",
            live.url(),
            user()
        );
        fs::write(dir.path().join("host.toml"), file).unwrap();
        let (coordinator, operator) = (connect("coordinator").await, connect("operator").await);
        Self {
            live,
            _monitored: monitored,
            dir,
            coordinator,
            operator,
        }
    }

    fn command(&self) -> Command {
        self.command_at("bin", "host.toml")
    }

    fn command_at(&self, bin: &str, file: &str) -> Command {
        let mut path = self.dir.path().join(bin).into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap());
        let mut command = Command::new(program());
        command
            .env("HGL_AI_HOST_FILE", self.dir.path().join(file))
            .env("PATH", path)
            .stdin(Stdio::null());
        command
    }

    /// Each kind has a durable of its own.
    async fn events(&self, durable: &str, kind: &str) -> Deliveries {
        self.operator
            .consume(durable, &[kind.to_owned()])
            .await
            .unwrap()
    }

    async fn ask(&self, hub: &NatsHub, kind: &str, body: Value) -> Value {
        let until = UtcClock.now() + chrono::Duration::seconds(60);
        match hub.request(Draft::new(kind, body), until).await.unwrap() {
            Answer::Reply(m) => m.body,
            Answer::NoAnswer { .. } => panic!("no answer to {kind}"),
        }
    }

    /// Also a barrier. The seat loop answers it, so it is past the step that
    /// published the last turn's end, and that turn's note is acknowledged. A
    /// stop before that leaves the worker's inbox held (#2538).
    async fn bind(&self) {
        let bind = json!({"worker":worker(),"number":1,"account":"login","model":"model-a",
            "host":HOST,"step":"dec-1"});
        let bound = self.ask(&self.coordinator, "req.bridge.bind", bind).await;
        assert_eq!(bound["state"], "done", "{bound}");
    }

    /// The health of the program that came up as `id`, the only one that runs.
    async fn health(&self, id: &Value) -> Value {
        let health = self.ask(&self.operator, "req.bridge.health", json!({}));
        let health = health.await["value"].take();
        assert_eq!(health["id"], *id, "{health}");
        health
    }

    /// The events of `kind` that the hub holds now.
    async fn published(&self, kind: &str) -> Vec<Message> {
        let through = self.operator.events_tail().await.unwrap();
        let mut after = Place::new(&through.stream, 0);
        let filters = [kind.to_owned()];
        let mut found = Vec::new();
        loop {
            let step = self.operator.event_next(&filters, &after, &through);
            after = match step.await.unwrap() {
                EventStep::Event(m) => {
                    let place = m.place.clone();
                    found.push(*m);
                    place
                }
                EventStep::Passed(place) => place,
                EventStep::End => return found,
                other => panic!("{other:?}"),
            };
        }
    }

    async fn connect(&self, unit: &str) -> NatsHub {
        self.live.connect(unit, Arc::new(UtcClock)).await.unwrap()
    }

    async fn note(&self, id: &str, kind: &str) {
        self.note_on(12, id, kind).await;
    }

    /// A note to the implementor of demo#`issue`.
    async fn note_on(&self, issue: u64, id: &str, kind: &str) {
        let about = About {
            repo: Some("demo".into()),
            issue: Some(issue),
            ..Default::default()
        };
        let note = Draft::new(kind, json!({"text":"work"})).id(id).about(about);
        self.coordinator
            .send_note_to(&worker_on(issue), note)
            .await
            .unwrap();
    }

    /// Bind the implementor of demo#`issue`, which is not [`worker`].
    async fn bind_on(&self, issue: u64) {
        let state = self.connect("state").await;
        let thread = json!({"repo":"demo","issue":issue,"parts":1,"comments":[],
            "issue_text":{"title":"Fix drain","author":"owner"},
            "folded":{"place":1,"id":format!("issue-{issue}")}});
        let name = format!("doc.state.thread.demo.{issue}");
        state.doc_create(&name, thread).await.unwrap();
        let bind = json!({"worker":worker_on(issue),"number":1,"account":"login",
            "model":"model-a","host":HOST,"step":format!("dec-{issue}")});
        let bound = self.ask(&self.coordinator, "req.bridge.bind", bind).await;
        assert_eq!(bound["state"], "done", "{bound}");
    }

    /// Run the note `capped-ISSUE` of the implementor up to its gate, `go.ISSUE`, which
    /// this gives.
    async fn capped(&self, issue: u64) -> PathBuf {
        let (go, at) = (
            self.pipe(&format!("go.{issue}")),
            self.pipe(&format!("at.{issue}")),
        );
        self.pipe(&format!("lives.{issue}"));
        self.note_on(issue, &format!("capped-{issue}"), "note.assign")
            .await;
        tokio::task::spawn_blocking(move || fs::read_to_string(at).unwrap())
            .await
            .unwrap();
        go
    }

    /// The host serves the control seat desk too.
    async fn desk(&self) {
        let rules = self.connect("rules").await;
        let doc = rules.doc_get("doc.rules.rules").await.unwrap().unwrap();
        let mut value = doc.value;
        value["seat"] =
            json!([{"name":"desk","role":"designer","model":"model-a","account":"login"}]);
        rules
            .doc_update("doc.rules.rules", value, doc.revision)
            .await
            .unwrap();
    }

    /// A note for desk that names no task, so its turn is the seat's own.
    async fn desk_note(&self, id: &str) {
        let note = Draft::new("note.assign", json!({"text":"work"})).id(id);
        self.coordinator.send_note("desk", note).await.unwrap();
    }

    /// A second bridge on this machine, for [`OTHER`] with a login of its own,
    /// which the mix allows.
    async fn second_host(&self) -> Program {
        let rules = self.connect("rules").await;
        let doc = rules.doc_get("doc.rules.rules").await.unwrap().unwrap();
        let mut value = doc.value;
        value["accounts"]["other"] = json!({"host":OTHER,"user":user(),"runtime":"codex"});
        value["mix"][0]["models"][0]["accounts"] = json!(["login", "other"]);
        rules
            .doc_update("doc.rules.rules", value, doc.revision)
            .await
            .unwrap();

        let at = self.dir.path().to_str().unwrap();
        fs::create_dir(self.dir.path().join("bin-b")).unwrap();
        fs::copy(
            self.dir.path().join("bin/roles"),
            self.dir.path().join("bin-b/roles"),
        )
        .unwrap();
        for (name, text) in [("seat-codex", ADAPTOR), ("hgl-ai", FRONT)] {
            let program = self.dir.path().join("bin-b").join(name);
            let text = text.replace("DIR", at).replace("HOST", OTHER);
            fs::write(&program, text).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let key = self.live.credential(&format!("bridge.{OTHER}")).render();
        fs::write(self.dir.path().join("key-b"), key).unwrap();
        let file = fs::read_to_string(self.dir.path().join("host.toml")).unwrap();
        let file = file
            .replace(HOST, OTHER)
            .replace("/bin/roles", "/bin-b/roles")
            .replace("/bridge'", "/bridge-b'")
            .replace("/key'", "/key-b'")
            .replace("[bridge.logins.login]", "[bridge.logins.other]");
        fs::write(self.dir.path().join("host-b.toml"), file).unwrap();
        let mut command = self.command_at("bin-b", "host-b.toml");
        Program(command.spawn().unwrap())
    }

    /// The pipe that the turn of the note `gated` reads before it ends.
    fn gate(&self) -> PathBuf {
        self.pipe("go")
    }

    fn pipe(&self, name: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: `name` is a C string that lives through the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        path
    }

    /// The turns that ran for the note `id`.
    fn runs(&self, id: &str) -> usize {
        let note = format!("\"id\":\"{id}\"");
        let lines = self.lines("requests");
        // Not its place in a later turn's history.
        let taken = |line: &&String| {
            line.split_once("\"notes\":[")
                .is_some_and(|(_, notes)| notes.contains(&note))
        };
        lines.iter().filter(taken).count()
    }

    /// The turn of the note `gated`, once `roles` was accepted and is at its gate.
    /// Only the first such turn says so.
    fn at_gate(&self) -> tokio::task::JoinHandle<String> {
        let pipe = self.pipe("gated");
        tokio::task::spawn_blocking(move || fs::read_to_string(pipe).unwrap())
    }

    /// How many starts and how many ends are published of all turns of the note `id`.
    async fn turns(&self, id: &str) -> (usize, usize) {
        let all = self.published("evt.bridge.turn").await;
        let names = |m: &&Message| {
            let notes = m.body["notes"].as_array();
            notes.is_some_and(|notes| notes.iter().any(|n| n["id"] == id))
        };
        let of: Vec<_> = all.iter().filter(names).map(|m| &m.body["id"]).collect();
        let turns = all.iter().filter(|m| of.contains(&&m.body["id"]));
        let (starts, ends): (Vec<_>, Vec<_>) = turns.partition(|m| m.body["phase"] == "started");
        (starts.len(), ends.len())
    }

    fn lines(&self, name: &str) -> Vec<String> {
        let text = fs::read_to_string(self.dir.path().join(name)).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }
}

impl Drop for Rig {
    /// A test that failed can leave a script at its pipe, and no program to end it.
    fn drop(&mut self) {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let mut open = fs::OpenOptions::new();
        let open = open.write(true).custom_flags(libc::O_NONBLOCK);
        // The test itself can be at the pipe `gated`, on a thread of its own.
        for name in [
            "go", "trees", "users", "gated", "freed", "go.12", "go.13", "at.12", "at.13",
        ] {
            if let Ok(mut pipe) = open.open(self.dir.path().join(name)) {
                let _ = pipe.write_all(b"go\n");
            }
        }
    }
}

/// The user of this test, whose own login the bridge reads without install's
/// helper.
fn user() -> String {
    let out = Command::new("id").arg("-un").output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn worker() -> Seat {
    worker_on(12)
}

fn worker_on(issue: u64) -> Seat {
    Seat::Worker {
        role: "impl".into(),
        repo: "demo".into(),
        issue,
    }
}

fn is_standby(health: &Value) -> bool {
    let checks = health["checks"].as_array().unwrap();
    checks.iter().any(|c| c["name"] == "standby")
}

/// The next event that `wanted` takes.
async fn next(events: &mut Deliveries, wanted: impl Fn(&Value) -> bool) -> Message {
    loop {
        let d = events.next().await.unwrap().unwrap();
        let m = d.message.clone().unwrap();
        d.ack().await.unwrap();
        if wanted(&m.body) {
            return m;
        }
    }
}

#[tokio::test]
async fn cli_and_live_health_report_the_formatter_of_the_bridge_login() {
    const SERIES: &str = env!("HGL_AI_RUST_SERIES");

    let rig = Rig::new().await;
    let bin = rig.dir.path().join("bin");
    let distribution = rig.dir.path().join("toolchain/bin");
    fs::create_dir_all(&distribution).unwrap();
    let script = |file: &Path, body: &str| {
        fs::write(file, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
    };
    script(
        &distribution.join("rustc"),
        &format!("[ \"$*\" = '--version' ] && echo 'rustc {SERIES}.2'"),
    );
    script(&distribution.join("rustfmt"), "[ \"$*\" = '--version' ]");
    let rustup = bin.join("rustup");
    let path = std::env::join_paths([
        distribution.as_path(),
        bin.as_path(),
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ])
    .unwrap();
    let command = || {
        let mut command = rig.command();
        command.env("PATH", &path);
        command
    };

    let mut ups = rig.events("formatter-ups", "evt.bridge.up").await;
    let running = Program(command().spawn().unwrap());
    let up = next(&mut ups, |_| true).await;
    let id = &up.body["id"];

    let check_both = async |level, detail| {
        let cli = command().args(["health", "--json"]).output().unwrap();
        assert!(cli.status.success(), "{cli:?}");
        let cli: Value = serde_json::from_slice(&cli.stdout).unwrap();
        for health in [cli, rig.health(id).await] {
            let row = health["checks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|check| check["name"] == "rustfmt")
                .unwrap();
            assert_eq!(row["level"], level, "{health}");
            assert!(row["detail"].as_str().unwrap().contains(detail), "{health}");
            if level == "warn" {
                let fix = row["fix"].as_str().unwrap();
                assert!(fix.contains("bridge login"), "{health}");
                assert!(
                    fix.contains(&format!(
                        "rustup toolchain install {SERIES} --component rustfmt"
                    )),
                    "{health}"
                );
            }
        }
    };
    check_both("ok", "toolchain/bin").await;

    fs::remove_file(distribution.join("rustfmt")).unwrap();
    script(
        &rustup,
        &format!("[ \"$*\" = 'run {SERIES} rustfmt --version' ]"),
    );
    check_both("ok", "through rustup").await;

    script(&rustup, "exit 1");
    check_both("warn", SERIES).await;
    assert!(running.stop().success());
}

#[tokio::test]
async fn the_program_answers_health_and_serves_a_bound_worker_across_a_restart() {
    let rig = Rig::new().await;
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let mut seats = rig.events("seats", "evt.bridge.seat").await;
    let mut accounts = rig.events("accounts", "evt.bridge.account").await;
    let mut rooms = rig.events("rooms", "evt.bridge.host").await;
    let running = Program::start(&rig);
    let up = next(&mut ups, |_| true).await;
    assert_eq!(up.env.sender, format!("bridge.{HOST}"));
    assert_eq!(up.body["host"], HOST);

    // The login is reported though no rule asked for it.
    let account = next(&mut accounts, |_| true).await;
    let expected = json!({"login":"login","user":user(),"host":HOST,"runtime":"codex",
        "signed_in":true,"account":"7a3c9e1b2d44","observed_at":account.body["observed_at"],
        "collected_at":account.body["collected_at"],"source_age_s":0,
        "buckets":[{"scope":"all","window":"5h","used_pct":12.5}],
        "adaptor":{"runtime":"codex","version":"1.0","proven":[],
            "login_dir":{"available":true,"how":"env","name":"CODEX_HOME"}}});
    assert_eq!(account.body, expected);
    assert_eq!(account.env.sender, format!("bridge.{HOST}"));

    let health = rig.ask(&rig.operator, "req.bridge.health", json!({})).await;
    assert_eq!(health["value"]["id"], up.body["id"], "{health}");
    let checks = health["value"]["checks"].as_array().unwrap();
    for name in [
        "seats",
        "settings",
        "programs",
        "load",
        "host",
        "login login",
    ] {
        let check = checks.iter().find(|c| c["name"] == name);
        assert_eq!(check.unwrap()["level"], "ok", "{health}");
    }

    // The load of this very machine.
    let reader = rig.connect(&format!("bridge.{HOST}")).await;
    let mut loads = reader
        .doc_watch(&format!("doc.bridge.load.{HOST}"))
        .await
        .unwrap();
    let load = loads.next().await.unwrap().unwrap().value;
    assert_eq!(load["host"], HOST);
    for figure in ["cores", "load_1", "mem_used_bytes", "disk_total_bytes"] {
        assert!(load["now"][figure].is_number(), "{figure}: {load}");
    }
    let [volume] = load["now"]["volumes"].as_array().unwrap().as_slice() else {
        panic!("{load}");
    };
    assert_eq!(volume["name"], "system", "{load}");
    let room = |figure: &str| volume[figure].as_u64().unwrap();
    assert!(
        0 < room("used_bytes") && room("used_bytes") <= room("total_bytes"),
        "{load}"
    );
    let store = json!({"used_bytes":0,"limit_bytes":STORE_LIMIT,"level":"ok"});
    assert_eq!(load["hub_store"], store, "{load}");

    // Its free room and its trees, as `tree list` has them.
    let room = next(&mut rooms, |_| true).await;
    assert_eq!(room.env.sender, format!("bridge.{HOST}"));
    assert!(room.body["work_root_free_gb"].is_u64(), "{}", room.body);
    let expected = json!({"host":HOST,"work_root_free_gb":room.body["work_root_free_gb"],
        "free_measured":true,"trees":[{"key":format!("{HOST}=demo=12"),"kind":"task",
            "task":{"repo":"demo","issue":12},"size_bytes":912,"build_bytes":null}]});
    assert_eq!(room.body, expected);

    rig.bind().await;
    rig.note("first", "note.assign").await;
    let ended = next(&mut turns, |b| b["phase"] == "ended").await;
    assert_eq!(ended.body["outcome"], "clean", "{}", ended.body);
    assert_eq!(ended.body["account"], "login");
    assert_eq!(ended.body["runtime"], "codex");
    assert_eq!(ended.body["model"], "model-a");
    assert_eq!(ended.body["notes"][0]["id"], "first");

    // A stop is clean, and the next start goes on from the saved session.
    rig.bind().await;
    assert!(running.stop().success());
    fs::write(rig.dir.path().join("signed-out"), "").unwrap();
    let running = Program::start(&rig);
    let out = next(&mut accounts, |b| b["signed_in"] == false).await;
    assert!(out.body.get("account").is_none(), "{}", out.body);
    let again = next(&mut ups, |_| true).await;
    assert_ne!(again.body["id"], up.body["id"]);
    // Its notes wait for the login, and go on once it is signed in.
    rig.note("second", "note.assign").await;
    let held = next(&mut seats, |b| b["held"]["queued"] == 1).await;
    assert_eq!(held.body["held"]["reason"], "login login: not signed in");
    assert_eq!(rig.lines("sessions"), [r#""new""#]);
    assert!(running.stop().success());
    fs::remove_file(rig.dir.path().join("signed-out")).unwrap();
    let running = Program::start(&rig);
    let ended = next(&mut turns, |b| b["phase"] == "ended").await;
    assert_eq!(ended.body["notes"][0]["id"], "second", "{}", ended.body);
    assert_eq!(rig.lines("sessions"), [r#""new""#, r#""resume""#]);

    // The task's end lets the adaptor forget the session.
    rig.note("closed", "note.closed").await;
    next(&mut seats, |b| b["state"] == "cleared").await;
    assert_eq!(rig.lines("adaptor"), ["forget"]);
    let bridge = rig.connect(&format!("bridge.{HOST}")).await;
    let doc = bridge.doc_get(DOC).await.unwrap().unwrap();
    assert_eq!(doc.value["cleared"], true);
    assert!(running.stop().success());
}

/// A roll of the built program (hgl-ai#4952). The test holds the lock as the bridge
/// before would, so health has one program to answer it.
#[tokio::test]
async fn a_second_program_stands_by_until_the_first_one_ends() {
    let rig = Rig::new().await;
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    fs::create_dir_all(rig.dir.path().join("bridge")).unwrap();
    let before = fs::File::create(rig.dir.path().join("bridge/bridge.lock")).unwrap();
    before.try_lock().unwrap();
    let first = Program::start(&rig);
    let up = next(&mut ups, |_| true).await;
    assert!(is_standby(&rig.health(&up.body["id"]).await));
    drop(before);
    let served = next(&mut ups, |_| true).await;
    assert_eq!(served.body["pid"], up.body["pid"]);
    assert!(!is_standby(&rig.health(&served.body["id"]).await));
    rig.bind().await;

    let second = Program::start(&rig);
    let up = next(&mut ups, |_| true).await;
    rig.note("beside", "note.assign").await;
    assert_eq!(turns_of(&mut turns, 1).await, ["beside"]);
    rig.bind().await;
    assert!(first.stop().success());
    // It served nothing before: it comes up again as it takes over.
    let served = next(&mut ups, |_| true).await;
    assert_eq!(served.body["pid"], up.body["pid"]);
    assert!(!is_standby(&rig.health(&served.body["id"]).await));
    rig.note("after", "note.assign").await;
    assert_eq!(turns_of(&mut turns, 1).await, ["after"]);
    rig.bind().await;
    assert!(second.stop().success());
}

/// The first one loses nothing, not even its running turn. No request is made after the
/// first standby ends: the hub can still give one to a pull that nobody reads.
#[tokio::test]
async fn a_standby_that_is_stopped_or_killed_costs_the_first_one_nothing() {
    let rig = Rig::new().await;
    let gate = rig.gate();
    let at_gate = rig.at_gate();
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let first = Program::start(&rig);
    next(&mut ups, |_| true).await;
    rig.bind().await;
    rig.note("gated", "note.assign").await;
    at_gate.await.unwrap();

    let stopped = Program::start(&rig);
    next(&mut ups, |_| true).await;
    assert!(stopped.stop().success());
    let killed = Program::start(&rig);
    next(&mut ups, |_| true).await;
    drop(killed);
    fs::write(&gate, "go\n").unwrap();
    assert_eq!(turns_of(&mut turns, 1).await, ["gated"]);
    assert_eq!(rig.runs("gated"), 1);
    rig.note("later", "note.assign").await;
    assert_eq!(turns_of(&mut turns, 1).await, ["later"]);
    assert!(first.stop().success());
}

/// A first program with the turn of the note `gated`, which was told to stop, and the second
/// one, which serves beside it. The first one's turn ends by the pipe.
async fn handed_over(rig: &Rig, ups: &mut Deliveries) -> (Program, Program, PathBuf) {
    let gate = rig.gate();
    let at_gate = rig.at_gate();
    let first = Program::start(rig);
    next(ups, |_| true).await;
    rig.bind().await;
    rig.note("gated", "note.assign").await;
    at_gate.await.unwrap();
    let second = Program::start(rig);
    let standby = next(ups, |_| true).await;
    first.term();
    // It comes up again once the first one has let its lock go.
    let serves = next(ups, |_| true).await;
    assert_eq!(serves.body["pid"], standby.body["pid"]);
    (first, second, gate)
}

/// Whether `body` is the end that a restart gives the turn of the note `id`.
fn cut(body: &Value, id: &str) -> bool {
    of(body, "failed", id) && body["ending"]["kind"] == "restart"
}

/// A roll with a running turn (hgl-ai#4089).
#[tokio::test]
async fn a_program_told_to_stop_ends_its_turn_beside_the_next_one() {
    let rig = Rig::new().await;
    rig.desk().await;
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let (first, second, gate) = handed_over(&rig, &mut ups).await;
    // The new one runs a turn of another seat, while the old one has its own.
    rig.desk_note("own-1").await;
    next(&mut turns, |b| of(b, "ended", "own-1")).await;
    assert_eq!(rig.turns("gated").await, (1, 0));
    rig.note("later", "note.assign").await;
    fs::write(&gate, "go\n").unwrap();
    let ended = next(&mut turns, |b| of(b, "ended", "gated")).await;
    assert_eq!(ended.body["outcome"], "clean", "{}", ended.body);
    assert!(first.ended().success());
    next(&mut turns, |b| of(b, "ended", "later")).await;
    assert_eq!(rig.turns("gated").await, (1, 1));
    assert_eq!((rig.runs("gated"), rig.runs("later")), (1, 1));
    rig.bind().await;
    assert!(second.stop().success());
}

/// The second signal does what a stop did before: exit 0, and the next bridge recovers.
#[tokio::test]
async fn a_second_signal_cuts_the_last_turn_short() {
    let rig = Rig::new().await;
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let (first, second, _gate) = handed_over(&rig, &mut ups).await;
    assert!(first.stop().success());
    next(&mut turns, |b| cut(b, "gated")).await;
    assert_eq!(rig.turns("gated").await, (1, 1));
    assert_eq!(rig.runs("gated"), 1);
    assert!(second.stop().success());
}

/// The old program crashes during the handover, alone or with the new one.
#[tokio::test]
async fn a_turn_of_a_program_that_crashes_in_the_handover_is_recovered_once() {
    for both in [false, true] {
        let rig = Rig::new().await;
        let mut ups = rig.events("ups", "evt.bridge.up").await;
        let mut turns = rig.events("turns", "evt.bridge.turn").await;
        let (first, second, _gate) = handed_over(&rig, &mut ups).await;
        drop(first);
        let last = if both {
            drop(second);
            Program::start(&rig)
        } else {
            second
        };
        next(&mut turns, |b| cut(b, "gated")).await;
        assert_eq!(rig.turns("gated").await, (1, 1));
        assert_eq!(rig.runs("gated"), 1);
        assert!(last.stop().success());
    }
}

/// Both programs have a turn with a capped command, and the new one is killed and starts
/// again. It starts a turn of that task again only after it recovered the first one, whose
/// command is left, and the old one's turn and command go on. `roles` ends what is left by
/// its run lock, which the script plays: no other unit starts here (design/v3, page 5), and
/// `a_run_that_outlived_its_role_ends_before_its_work_is_committed` of `roles` has the real
/// one.
#[tokio::test]
async fn a_new_program_that_is_killed_leaves_the_old_ones_command_alone() {
    let rig = Rig::new().await;
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let first = Program::start(&rig);
    next(&mut ups, |_| true).await;
    rig.bind().await;
    rig.bind_on(13).await;
    let go = rig.capped(12).await;
    let second = Program::start(&rig);
    next(&mut ups, |_| true).await;
    first.term();
    next(&mut ups, |_| true).await;
    rig.capped(13).await;
    drop(second);
    let third = Program::start(&rig);
    next(&mut turns, |b| cut(b, "capped-13")).await;
    // A closure passes the note that the killed one did not return.
    rig.note_on(13, "over-13", "note.closed").await;
    next(&mut turns, |b| of(b, "ended", "over-13")).await;
    assert_eq!(rig.lines("left"), ["13"]);
    let old: i32 = rig.lines("run.12")[0].parse().unwrap();
    // SAFETY: signal 0 only asks whether the process is there.
    assert_eq!(unsafe { libc::kill(old, 0) }, 0);
    assert_eq!(rig.turns("capped-12").await, (1, 0));
    fs::write(&go, "go\n").unwrap();
    let ended = next(&mut turns, |b| of(b, "ended", "capped-12")).await;
    assert_eq!(ended.body["outcome"], "clean", "{}", ended.body);
    assert!(first.ended().success());
    assert_eq!(rig.runs("capped-12"), 1);
    assert_eq!(rig.runs("capped-13"), 1);
    assert!(third.stop().success());
}

/// A turn starts and ends while the listing with the sizes does not end, nor the one without
/// them where `held`. `dead`: a turn that no document names still has the tree.
async fn a_turn_beside_the_listings(held: bool, dead: bool) {
    let rig = Rig::new().await;
    let trees = rig.pipe("trees");
    let users = held.then(|| rig.pipe("users"));
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let mut rooms = rig.events("rooms", "evt.bridge.host").await;
    let user = json!({"kind":"turn","seat":worker(),
        "turn":format!("20261216T220800Z-{HOST}-impl-demo-12-1-1")});
    let freed = dead.then(|| {
        fs::write(rig.dir.path().join("user"), user.to_string()).unwrap();
        let pipe = rig.pipe("freed");
        tokio::task::spawn_blocking(move || fs::read_to_string(pipe).unwrap())
    });
    let free = async {
        if let Some(freed) = freed {
            let asked: Value = serde_json::from_str(&freed.await.unwrap()).unwrap();
            assert_eq!(asked, json!({"key":format!("{HOST}=demo=12"),"user":user}));
        }
    };
    tokio::pin!(free);
    let running = Program::start(&rig);
    if !held {
        // By the listing alone: nothing is to start yet.
        free.as_mut().await;
    }
    rig.bind().await;
    rig.note("first", "note.assign").await;
    if held {
        free.await;
    }
    let ended = next(&mut turns, |b| b["phase"] == "ended").await;
    assert_eq!(ended.body["outcome"], "clean", "{}", ended.body);
    assert!(rig.published("evt.bridge.host").await.is_empty());
    // Each is opened once the script reads it, so the listing did run meanwhile.
    for pipe in users.iter().chain([&trees]) {
        fs::write(pipe, "go\n").unwrap();
    }
    let room = next(&mut rooms, |_| true).await;
    assert_eq!(room.body["trees"][0]["key"], format!("{HOST}=demo=12"));
    assert_eq!(room.body["trees"][0]["size_bytes"], 912);
    rig.bind().await;
    assert!(running.stop().success());
}

/// The listing walks every tree of the host, and the seat loop does not wait for it.
#[tokio::test]
async fn a_listing_that_does_not_end_delays_no_turn() {
    a_turn_beside_the_listings(true, false).await;
}

/// No document names the turn that has the tree any more: the first listing does
/// (hgl-ai#5032), and does not wait for the sizes (hgl-ai#8586).
#[tokio::test]
async fn a_start_frees_the_tree_of_a_turn_that_only_the_listing_names() {
    a_turn_beside_the_listings(false, true).await;
}

/// Where no listing ends, the start asks for its own tree (hgl-ai#8586).
#[tokio::test]
async fn a_turn_has_its_tree_freed_while_no_listing_ends() {
    a_turn_beside_the_listings(true, true).await;
}

/// The builder's record of the build that `request` asked for, and the summary
/// that its `note.build` carries.
async fn built(builder: &NatsHub, request: &Message) -> Value {
    let summary = json!({"v":1,"id":BUILD,"repo":"demo","head":HEAD,"host":"build-a",
        "platform":"linux","arch":"x86_64","executor":"local","status":"pass",
        "steps":[{"name":"compile","status":"pass"}],
        "started_at":"20261217T000000Z","log_dir":""});
    let mut record = summary.clone();
    record["purpose"] = json!("iterate");
    record["unit"] = json!("demo");
    record["notify_parts"] = json!(worker());
    record["asked"] = json!({"request":{"env":request.env,"body":request.body}});
    let name = format!("doc.builder.build.{BUILD}");
    builder.doc_create(&name, record).await.unwrap();
    summary
}

/// An open ask outlives the program. Its reply is sent while no bridge runs,
/// the next one gives it to one turn, and a further restart does not run it
/// again. The ask's request is answered before the first stop: a stop that cuts
/// its turn can leave the note unacknowledged, which holds the inbox (#2538).
#[tokio::test]
async fn an_open_ask_survives_a_restart_and_its_reply_is_admitted_once() {
    let rig = Rig::new().await;
    let builder = rig.connect(BUILDER).await;
    let bridge = rig.connect(&format!("bridge.{HOST}")).await;
    let mut requests = builder.requests("builder").await.unwrap();
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let mut notes = rig.events("notes", "evt.bridge.note").await;
    let running = Program::start(&rig);
    next(&mut ups, |_| true).await;
    rig.bind().await;
    rig.note("asks", "note.assign").await;
    let delivery = requests.next().await.unwrap().unwrap();
    let request = delivery.message.clone().unwrap();
    delivery.ack().await.unwrap();
    let ask = request.env.id.clone();
    let reply = json!({"id":ask,"state":"accepted","value":{"id":BUILD}});
    builder.answer(&request, reply).await.unwrap();

    let mut seen = Vec::new();
    let mut ended = async |turns: &mut Deliveries, note: &str| loop {
        let turn = next(turns, |_| true).await.body;
        seen.push(format!("{} {}", turn["phase"], turn["notes"][0]["id"]).replace('"', ""));
        if turn["phase"] == "ended" && turn["notes"][0]["id"] == note {
            break turn;
        }
    };
    ended(&mut turns, "asks").await;
    rig.bind().await;
    let doc = bridge.doc_get(DOC).await.unwrap().unwrap().value;
    let open = &doc["asks"][0];
    assert_eq!(open["id"], ask.as_str(), "{doc}");
    assert_eq!(open["ref"], BUILD, "{doc}");
    assert!(open.get("request").is_none(), "not accepted: {doc}");

    // The wait is open, and its reply arrives with no bridge to take it.
    assert!(running.stop().success());
    let summary = built(&builder, &request).await;
    let about = About {
        repo: Some("demo".into()),
        issue: Some(12),
        ask: Some(ask.clone()),
        ..Default::default()
    };
    let note = Draft::new("note.build", summary).id("built").about(about);
    builder.send_note_to(&worker(), note).await.unwrap();
    let running = Program::start(&rig);

    let admitted = next(&mut notes, |b| {
        b["note"] == "built" && b["state"] == "ended"
    })
    .await;
    let about = admitted.env.about.as_ref().and_then(|a| a.ask.as_deref());
    assert_eq!(about, Some(ask.as_str()), "{}", admitted.body);
    let turn = ended(&mut turns, "built").await;
    assert_eq!(turn["outcome"], "clean", "{turn}");
    rig.bind().await;
    let doc = bridge.doc_get(DOC).await.unwrap().unwrap().value;
    assert_eq!(doc["asks"], json!([]), "{doc}");

    // Nothing runs the reply again: the next turn after a restart is that of
    // the next note.
    assert!(running.stop().success());
    let running = Program::start(&rig);
    rig.note("after", "note.assign").await;
    ended(&mut turns, "after").await;
    assert_eq!(
        seen,
        [
            "started asks",
            "ended asks",
            "started built",
            "ended built",
            "started after",
            "ended after",
        ]
    );
    let requests = rig.lines("requests");
    let given: Vec<Value> = requests
        .iter()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["notes"][0].clone())
        .filter(|note| note["note"]["env"]["id"] == "built")
        .collect();
    assert_eq!(given.len(), 1, "{requests:#?}");
    assert_eq!(given[0]["matched"]["id"], ask.as_str(), "{given:#?}");
    assert!(running.stop().success());
}

/// The builder's and the tester's records of the release tests of the build
/// that `request` asked for, and the summary that the run's `note.test`
/// carries.
async fn released(builder: &NatsHub, tester: &NatsHub, request: &Message) -> Value {
    built(builder, request).await;
    let name = format!("doc.builder.build.{BUILD}");
    let doc = builder.doc_get(&name).await.unwrap().unwrap();
    let mut record = doc.value;
    record["purpose"] = json!("ready");
    record["test"] = json!({"release":true});
    builder
        .doc_update(&name, record, doc.revision)
        .await
        .unwrap();

    let summary = json!({"v":1,"id":RUN,"build":BUILD,"kind":"release","purpose":"ready",
        "repo":"demo","head":HEAD,"host":"build-a","platform":"linux","arch":"x86_64",
        "executor":"local","status":"pass","steps":[{"name":"unit","status":"pass","exit":0}],
        "tests":{"passed":1,"failed":0,"skipped":0},"started_at":"20261217T000000Z",
        "log_dir":""});
    let mut run = summary.clone();
    run["builder"] = json!("build-a");
    run["unit"] = json!("demo");
    run["notify_parts"] = json!(worker());
    run["asked"] = json!({"event":{"kind":"evt.builder.built","id":"built-1","build":BUILD,
        "purpose":"ready","unit":"demo","ask":request.env.id,"worktree_trigger":"full",
        "notify_parts":worker()}});
    let name = format!("doc.tester.run.{RUN}");
    tester.doc_create(&name, run).await.unwrap();
    summary
}

/// The next `count` ends of turns, each as its note's id. Every turn starts
/// and ends once, in turn.
async fn turns_of(turns: &mut Deliveries, count: usize) -> Vec<String> {
    let mut ended = Vec::new();
    while ended.len() < count {
        let started = next(turns, |_| true).await.body;
        assert_eq!(started["phase"], "started", "{started}");
        let end = next(turns, |_| true).await.body;
        assert_eq!(end["phase"], "ended", "{end}");
        assert_eq!(end["id"], started["id"], "{end}");
        assert_eq!(end["outcome"], "clean", "{end}");
        ended.push(end["notes"][0]["id"].as_str().unwrap().to_owned());
    }
    ended
}

/// The built program on the live hub (#2538): a worker waits for its release
/// tests while other notes of its inbox wait too. The reply passes them, though
/// a restart comes between; they follow in their order, each with its text.
#[tokio::test]
async fn a_release_pass_passes_the_notes_that_wait_and_they_follow_in_order() {
    let rig = Rig::new().await;
    let (builder, tester) = (rig.connect(BUILDER).await, rig.connect(TESTER).await);
    let mut requests = builder.requests("builder").await.unwrap();
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let mut notes = rig.events("notes", "evt.bridge.note").await;
    let running = Program::start(&rig);
    next(&mut ups, |_| true).await;
    rig.bind().await;
    rig.note("ships", "note.assign").await;
    let delivery = requests.next().await.unwrap().unwrap();
    let request = delivery.message.clone().unwrap();
    delivery.ack().await.unwrap();
    let ask = request.env.id.clone();
    let reply = json!({"id":ask,"state":"accepted","value":{"id":BUILD}});
    builder.answer(&request, reply).await.unwrap();
    assert_eq!(turns_of(&mut turns, 1).await, ["ships"]);
    let summary = released(&builder, &tester, &request).await;

    // Three notes wait behind the ask, and a pass from another sender than the
    // tester, which answers nothing.
    let about = About {
        repo: Some("demo".into()),
        issue: Some(12),
        ask: Some(ask.clone()),
        head: Some(HEAD.into()),
        ..Default::default()
    };
    let pass = |id: &str| {
        Draft::new("note.test", summary.clone())
            .id(id)
            .about(about.clone())
    };
    for id in ["held-1", "held-2", "held-3"] {
        rig.note(id, "note.assign").await;
    }
    builder
        .send_note_to(&worker(), pass("wrong"))
        .await
        .unwrap();
    next(&mut notes, |b| b["note"] == "wrong").await;

    // The stop gives them back: the next start has them at once.
    rig.bind().await;
    assert!(running.stop().success());
    let running = Program::start(&rig);
    next(&mut ups, |_| true).await;
    tester
        .send_note_to(&worker(), pass("passed"))
        .await
        .unwrap();

    assert_eq!(
        turns_of(&mut turns, 5).await,
        ["passed", "held-1", "held-2", "held-3", "wrong"]
    );
    // Every turn is over, so every Ready that any of them made is on the hub.
    let ready = rig.published("evt.roles.ready").await;
    assert_eq!(ready.len(), 1, "{ready:#?}");
    let about = ready[0].env.about.as_ref().and_then(|a| a.head.as_deref());
    assert_eq!(about, Some(HEAD));
    let bridge = rig.connect(&format!("bridge.{HOST}")).await;
    let doc = bridge.doc_get(DOC).await.unwrap().unwrap().value;
    assert_eq!(doc["asks"], json!([]), "{doc}");
    assert!(running.stop().success());

    let given: Vec<Value> = rig
        .lines("requests")
        .iter()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["notes"][0].clone())
        .collect();
    let ids: Vec<&str> = given
        .iter()
        .filter_map(|n| n["note"]["env"]["id"].as_str())
        .collect();
    assert_eq!(
        ids,
        ["ships", "passed", "held-1", "held-2", "held-3", "wrong"]
    );
    assert_eq!(given[1]["matched"]["id"], ask.as_str(), "{given:#?}");
    for note in &given[2..5] {
        assert_eq!(note["note"]["body"], json!({"text":"work"}), "{note}");
    }
    assert!(given[5].get("matched").is_none(), "{given:#?}");
}

/// A build ask of the worker, open and accepted, after the turn of the note
/// `id` that made it.
async fn asked(rig: &Rig, id: &str, requests: &mut Deliveries, builder: &NatsHub) -> Message {
    rig.note(id, "note.assign").await;
    let delivery = requests.next().await.unwrap().unwrap();
    let request = delivery.message.clone().unwrap();
    delivery.ack().await.unwrap();
    let reply = json!({"id":request.env.id,"state":"accepted","value":{"id":BUILD}});
    builder.answer(&request, reply).await.unwrap();
    request
}

/// Put `holds` in the rules.
async fn hold(rules: &NatsHub, holds: Value) {
    let doc = rules.doc_get("doc.rules.rules").await.unwrap().unwrap();
    let mut value = doc.value;
    value["dispatch_hold"]["holds"] = holds;
    rules
        .doc_update("doc.rules.rules", value, doc.revision)
        .await
        .unwrap();
}

/// A rules hold stops the reply of a waiting worker too, and a closure of its
/// task passes the notes that wait, each of which then ends as one drop.
#[tokio::test]
async fn a_hold_stops_the_reply_and_a_closure_passes_the_notes_that_wait() {
    let rig = Rig::new().await;
    let (builder, rules) = (rig.connect(BUILDER).await, rig.connect("rules").await);
    let mut requests = builder.requests("builder").await.unwrap();
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let mut notes = rig.events("notes", "evt.bridge.note").await;
    let mut seats = rig.events("seats", "evt.bridge.seat").await;
    let running = Program::start(&rig);
    next(&mut ups, |_| true).await;
    rig.bind().await;
    let request = asked(&rig, "asks", &mut requests, &builder).await;
    assert_eq!(turns_of(&mut turns, 1).await, ["asks"]);
    let summary = built(&builder, &request).await;

    let held = json!([{"id":7,"by":"operator","reason":"maintenance","at":"20261219T120000Z",
        "covers":{"kind":"seat","seat":worker()}}]);
    hold(&rules, held).await;
    next(&mut seats, |b| b["state"] == "held").await;
    rig.note("held", "note.assign").await;
    let about = About {
        repo: Some("demo".into()),
        issue: Some(12),
        ask: Some(request.env.id.clone()),
        ..Default::default()
    };
    let reply = Draft::new("note.build", summary).id("built").about(about);
    builder.send_note_to(&worker(), reply).await.unwrap();
    next(&mut notes, |b| b["note"] == "built").await;
    // Both are taken, and no turn of either started.
    let started = rig.published("evt.bridge.turn").await;
    assert_eq!(started.len(), 2, "{started:#?}");

    hold(&rules, json!([])).await;
    assert_eq!(turns_of(&mut turns, 2).await, ["built", "held"]);

    asked(&rig, "ships", &mut requests, &builder).await;
    assert_eq!(turns_of(&mut turns, 1).await, ["ships"]);
    rig.note("waits", "note.assign").await;
    next(&mut notes, |b| b["note"] == "waits").await;
    rig.note("over", "note.closed").await;
    assert_eq!(turns_of(&mut turns, 1).await, ["over"]);
    let dropped = next(&mut notes, |b| {
        b["note"] == "waits" && b["state"] == "ended"
    })
    .await;
    assert_eq!(dropped.body["end"], "drop", "{}", dropped.body);
    next(&mut seats, |b| b["state"] == "cleared").await;
    let drops = rig.published("evt.bridge.note").await;
    let drops = drops.iter().filter(|m| m.body["end"] == "drop");
    assert_eq!(drops.count(), 1);
    assert!(running.stop().success());
}

/// The operator's command on the live hub (#4309): the hold of a worker stands,
/// and of its notes one is given up, one goes to a control seat and one has its
/// turn here. The last waits for a beat of the bridge, which is 30 s.
#[tokio::test]
async fn an_operator_takes_notes_past_a_hold_by_the_command() {
    let rig = Rig::new().await;
    let (rules, builder) = (rig.connect("rules").await, rig.connect(BUILDER).await);
    let doc = rules.doc_get("doc.rules.rules").await.unwrap().unwrap();
    let mut value = doc.value;
    value["seat"] = json!([{"name":"desk","role":"designer","model":"model-a","account":"login"}]);
    rules
        .doc_update("doc.rules.rules", value, doc.revision)
        .await
        .unwrap();
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let mut notes = rig.events("notes", "evt.bridge.note").await;
    let mut seats = rig.events("seats", "evt.bridge.seat").await;
    let running = Program::start(&rig);
    next(&mut ups, |_| true).await;
    rig.bind().await;
    let held = json!([{"id":7,"by":"operator","reason":"maintenance","at":"20261219T120000Z",
        "covers":{"kind":"seat","seat":worker()}}]);
    hold(&rules, held).await;
    next(&mut seats, |b| {
        b["seat"] == json!(worker()) && b["state"] == "held"
    })
    .await;
    for id in ["wrong", "goes"] {
        rig.note(id, "note.assign").await;
        next(&mut notes, |b| b["note"] == id).await;
    }
    let about = About {
        repo: Some("demo".into()),
        issue: Some(12),
        ..Default::default()
    };
    let moves = Draft::new("note.assign", json!({"text":"work"})).id("moves");
    builder
        .send_note_to(&worker(), moves.about(about))
        .await
        .unwrap();
    next(&mut notes, |b| b["note"] == "moves").await;
    assert!(rig.published("evt.bridge.turn").await.is_empty());

    let key = rig.live.credential("operator").render();
    fs::write(rig.dir.path().join("operator"), key).unwrap();
    let file = format!(
        "[hub]\nurl = '{}'\ncredential = '{}'\n",
        rig.live.url(),
        rig.dir.path().join("operator").display()
    );
    fs::write(rig.dir.path().join("operator.toml"), file).unwrap();
    let way = |words: &str| {
        let mut command = rig.command_at("bin", "operator.toml");
        command.arg("override").args(words.split(' '));
        command.args(["--at", "none", "--reason", "it stands still"]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = command.spawn().unwrap();
        tokio::task::spawn_blocking(move || {
            let out = child.wait_with_output().unwrap();
            let said = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
            (out.status.success(), said)
        })
    };
    let goes = way("deliver goes");
    let (well, said) = way("drop wrong").await.unwrap();
    assert!(well && said.starts_with("drop wrong done"), "{said}");
    let end = next(&mut notes, |b| b["note"] == "wrong").await;
    assert_eq!(end.body["end"], "drop");
    let (well, said) = way("drop wrong").await.unwrap();
    assert!(!well && said.contains("it was dropped"), "{said}");
    let (well, said) = way("move moves desk").await.unwrap();
    assert!(well, "{said}");
    let mut ran = turns_of(&mut turns, 2).await;
    ran.sort();
    assert_eq!(ran, ["goes", "moves"]);
    let (well, said) = goes.await.unwrap();
    assert!(well && said.starts_with("deliver goes done"), "{said}");
    let started = rig.published("evt.bridge.turn").await;
    let started: Vec<_> = started
        .iter()
        .filter(|m| m.body["phase"] == "started")
        .map(|m| (m.body["notes"][0]["id"].clone(), m.body["seat"].clone()))
        .collect();
    assert_eq!(started.len(), 2);
    let desk = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    assert!(started.contains(&(json!("moves"), desk)), "{started:?}");
    assert!(
        started.contains(&(json!("goes"), json!(worker()))),
        "{started:?}"
    );
    assert!(running.stop().success());
}

/// The built program on the live hub (#2538): a control seat's topic waits for
/// its build while other notes of the task wait at the seat's inbox. The topic
/// was not known when the inbox was opened.
/// The reply passes them, though a restart comes between; they follow in their
/// order, each with its text.
#[tokio::test]
async fn a_reply_reaches_a_control_seats_topic_past_the_notes_that_wait() {
    let rig = Rig::new().await;
    rig.desk().await;
    let builder = rig.connect(BUILDER).await;
    let mut requests = builder.requests("builder").await.unwrap();
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let mut notes = rig.events("notes", "evt.bridge.note").await;
    let running = Program::start(&rig);
    next(&mut ups, |_| true).await;

    let send = async |id: &str| {
        let about = About {
            repo: Some("demo".into()),
            issue: Some(12),
            ..Default::default()
        };
        let note = Draft::new("note.assign", json!({"text":id}))
            .id(id)
            .about(about);
        rig.coordinator.send_note("desk", note).await.unwrap();
    };
    send("asks").await;
    let delivery = requests.next().await.unwrap().unwrap();
    let request = delivery.message.clone().unwrap();
    delivery.ack().await.unwrap();
    let reply = json!({"id":request.env.id,"state":"accepted","value":{"id":BUILD}});
    builder.answer(&request, reply).await.unwrap();
    assert_eq!(turns_of(&mut turns, 1).await, ["asks"]);
    let topic = Seat::Topic {
        name: "desk".into(),
        repo: "demo".into(),
        issue: 12,
    };
    let summary = built(&builder, &request).await;
    let name = format!("doc.builder.build.{BUILD}");
    let doc = builder.doc_get(&name).await.unwrap().unwrap();
    let mut record = doc.value;
    record["notify_parts"] = json!(topic);
    builder
        .doc_update(&name, record, doc.revision)
        .await
        .unwrap();

    let held = ["held-1", "held-2", "held-3"];
    for id in held {
        send(id).await;
    }
    next(&mut notes, |b| b["note"] == "held-3").await;
    assert!(running.stop().success());
    let running = Program::start(&rig);
    next(&mut ups, |_| true).await;
    let about = About {
        repo: Some("demo".into()),
        issue: Some(12),
        ask: Some(request.env.id.clone()),
        ..Default::default()
    };
    let reply = Draft::new("note.build", summary).id("built").about(about);
    builder.send_note_to(&topic, reply).await.unwrap();

    assert_eq!(
        turns_of(&mut turns, 4).await,
        ["built", "held-1", "held-2", "held-3"]
    );
    assert!(running.stop().success());
    let given: Vec<Value> = rig
        .lines("requests")
        .iter()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["notes"][0].clone())
        .collect();
    assert_eq!(given.len(), 5, "{given:#?}");
    assert_eq!(
        given[1]["matched"]["id"],
        request.env.id.as_str(),
        "{given:#?}"
    );
    for (note, id) in given[2..].iter().zip(held) {
        assert_eq!(note["note"]["body"], json!({"text":id}), "{note}");
    }
}

/// Whether `body` states `phase` of the turn of the note `id`, where its start
/// named the note.
fn of(body: &Value, phase: &str, id: &str) -> bool {
    body["phase"] == phase && body["notes"][0]["id"] == id
}

/// A worker bound over while its turn runs, on two built programs: the bridge
/// that takes the bind states the one end of that turn, and the note, which the
/// second host is given again, runs no other. The next note runs there.
#[tokio::test]
async fn a_displaced_workers_note_gets_no_second_turn() {
    let rig = Rig::new().await;
    let gate = rig.gate();
    let at_gate = rig.at_gate();
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let first = Program::start(&rig);
    next(&mut ups, |_| true).await;
    let second = rig.second_host().await;
    next(&mut ups, |b| b["host"] == OTHER).await;
    rig.bind().await;
    rig.note("gated", "note.assign").await;
    let started = next(&mut turns, |b| of(b, "started", "gated")).await;
    // The start is stated before `roles` is answered: a bind that comes in between
    // leaves it nothing to run.
    assert_eq!(started.body["id"], at_gate.await.unwrap().trim());

    let over = json!({"worker":worker(),"number":2,"account":"other","model":"model-a",
        "host":OTHER,"step":"dec-2","over":true});
    let bound = rig.ask(&rig.coordinator, "req.bridge.bind", over).await;
    assert_eq!(bound["state"], "done", "{bound}");
    let turn = started.body["id"].clone();
    let displaced = next(&mut turns, |b| b["phase"] == "ended" && b["id"] == turn).await;
    assert_eq!(displaced.body["outcome"], "displaced", "{}", displaced.body);
    assert_eq!(displaced.env.sender, format!("bridge.{OTHER}"));

    rig.note("next", "note.assign").await;
    let started = next(&mut turns, |b| of(b, "started", "next")).await;
    assert_eq!(started.body["host"], OTHER, "{}", started.body);
    let turn = started.body["id"].clone();
    next(&mut turns, |b| b["phase"] == "ended" && b["id"] == turn).await;
    assert_eq!((rig.runs("gated"), rig.runs("next")), (1, 1));
    assert_eq!(rig.turns("gated").await, (1, 1));
    // This `roles` does not hear that its turn is to end, and a stop waits for it.
    fs::write(&gate, "go\n").unwrap();
    assert!(first.stop().success());
    assert!(second.stop().success());
}

/// The built program stops after it decided a turn's end and before the hub took
/// it: the events' stream takes no message then. The note stays unsettled. The
/// next start states that end once, and the note, given again, runs no turn.
#[tokio::test]
async fn an_end_decided_before_a_restart_is_published_once_and_runs_nothing() {
    let rig = Rig::new().await;
    let gate = rig.gate();
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let bridge = rig.connect(&format!("bridge.{HOST}")).await;
    let running = Program::start(&rig);
    next(&mut ups, |_| true).await;
    rig.bind().await;
    rig.note("gated", "note.assign").await;
    next(&mut turns, |b| of(b, "started", "gated")).await;

    let admin = rig.live.admin();
    let events = admin.get_stream("EVT").await.unwrap();
    let kept = events.cached_info().config.clone();
    let mut full = kept.clone();
    full.max_message_size = 1;
    admin.update_stream(&full).await.unwrap();
    let mut doc = bridge.doc_watch(DOC).await.unwrap();
    fs::write(&gate, "go\n").unwrap();
    let decided = loop {
        let value = doc.next().await.unwrap().unwrap().value;
        let last = value["turns"].as_array().and_then(|t| t.last());
        if let Some(end) = last
            && value.get("turn").is_none()
        {
            break end.clone();
        }
    };
    assert_ne!(decided["published"], true, "{decided}");
    running.stop();
    assert_eq!(rig.turns("gated").await, (1, 0));
    assert_eq!(unsettled(&rig).await, 1);
    admin.update_stream(&kept).await.unwrap();

    let running = Program::start(&rig);
    let ended = next(&mut turns, |b| {
        b["phase"] == "ended" && b["id"] == decided["body"]["id"]
    })
    .await;
    assert_eq!(ended.body, decided["body"]);
    rig.note("next", "note.assign").await;
    let started = next(&mut turns, |b| of(b, "started", "next")).await;
    let turn = started.body["id"].clone();
    next(&mut turns, |b| b["phase"] == "ended" && b["id"] == turn).await;
    rig.bind().await;
    assert_eq!((rig.runs("gated"), rig.runs("next")), (1, 1));
    assert_eq!(rig.turns("gated").await, (1, 1));
    assert_eq!(unsettled(&rig).await, 0);
    assert!(running.stop().success());
}

/// A control seat runs turns whose ends together are more than its document may
/// hold, and a worker is served all the while (#2539). An end that a stop then
/// leaves unpublished goes out once, as it was decided.
#[tokio::test]
async fn a_control_seat_outlives_the_limit_of_its_document() {
    let rig = Rig::new().await;
    rig.desk().await;
    let gate = rig.gate();
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let bridge = rig.connect(&format!("bridge.{HOST}")).await;
    let running = Program::start(&rig);
    next(&mut ups, |_| true).await;
    rig.bind().await;
    let mut stated = 0;
    for n in 0..5 {
        let own = format!("own-{n}");
        let mut waits = vec![own.clone(), format!("work-{n}")];
        rig.desk_note(&waits[0]).await;
        rig.note(&waits[1], "note.assign").await;
        while !waits.is_empty() {
            let end = next(&mut turns, |b| b["phase"] != "started").await.body;
            assert_eq!(end["outcome"], "clean", "{}", end["error"]);
            let id = end["notes"][0]["id"].as_str().unwrap();
            waits.retain(|w| w != id);
            if id == own {
                stated += end.to_string().len();
            }
        }
        let value = bridge.doc_get(DESK).await.unwrap().unwrap().value;
        let ends = value["turns"].as_array().unwrap();
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0]["body"]["notes"][0]["id"], own.as_str());
        assert!(value.to_string().len() < MAX_DOC_BYTES / 2);
    }
    assert!(stated > MAX_DOC_BYTES, "{stated}");

    rig.desk_note("own-gated").await;
    next(&mut turns, |b| of(b, "started", "own-gated")).await;
    let mut doc = bridge.doc_watch(DESK).await.unwrap();
    let admin = rig.live.admin();
    let events = admin.get_stream("EVT").await.unwrap();
    let kept = events.cached_info().config.clone();
    let mut full = kept.clone();
    // Only the end is larger: the seat's own events still go out before it.
    full.max_message_size = 100_000;
    admin.update_stream(&full).await.unwrap();
    fs::write(&gate, "go\n").unwrap();
    let decided = loop {
        let value = doc.next().await.unwrap().unwrap().value;
        if value.get("turn").is_none() {
            break value["turns"].clone();
        }
    };
    assert_eq!(decided.as_array().unwrap().len(), 1);
    assert_eq!(decided[0]["body"]["notes"][0]["id"], "own-gated");
    assert_eq!(decided[0]["published"], false);
    running.stop();
    assert_eq!(rig.turns("own-gated").await, (1, 0));
    admin.update_stream(&kept).await.unwrap();

    let running = Program::start(&rig);
    let ended = next(&mut turns, |b| of(b, "ended", "own-gated")).await;
    assert_eq!(json!(ended.env.id), decided[0]["id"]);
    assert_eq!(ended.body, decided[0]["body"]);
    rig.note("work-last", "note.assign").await;
    next(&mut turns, |b| of(b, "ended", "work-last")).await;
    assert_eq!(rig.runs("own-gated"), 1);
    assert_eq!(rig.turns("own-gated").await, (1, 1));
    assert!(running.stop().success());
}

/// How many notes the bridge's readers on the hub hold unsettled or have still
/// to be given.
async fn unsettled(rig: &Rig) -> u64 {
    let notes = rig.live.admin().get_stream("NOTE").await.unwrap();
    let mut readers = notes.consumers();
    let mut found = 0;
    while let Some(reader) = readers.next().await {
        let reader = reader.unwrap();
        if reader.name.starts_with("bridge+") {
            found += reader.num_ack_pending as u64 + reader.num_pending;
        }
    }
    found
}

#[tokio::test]
async fn a_start_without_a_hub_or_its_settings_ends_and_says_so() {
    let dir = OwnedDir::new("bridge").unwrap();
    let file = dir.path().join("host.toml");
    let run = |text: &str, file: &Path| {
        fs::write(file, text).unwrap();
        let mut command = Command::new(program());
        let out = command.env("HGL_AI_HOST_FILE", file).output().unwrap();
        (out.status.code(), String::from_utf8(out.stderr).unwrap())
    };
    let bridge = format!(
        "[bridge]\nhost = '{HOST}'\nroles = 'roles'\ndata_dir = '{}'\ncontracts = '../../contracts'\n",
        dir.path().display()
    );
    let (code, why) = run(&bridge, &file);
    assert_eq!(code, Some(1));
    assert!(why.contains("no [bridge.hub]"), "{why}");
    let (code, why) = run(&format!("{bridge}hubb = 1\n"), &file);
    assert_eq!(code, Some(1));
    assert!(why.contains("hubb"), "{why}");
}

/// While a turn runs, a new login is added and the running turn's login is
/// renewed via per-login files under `<data_dir>/logins/`. Neither touches
/// `host.toml`: the bridge reports both changes while the turn is still in
/// flight, and the turn goes on, reads its host file and login, and ends with
/// its receipt (hgl-ai#5684). Waits for one beat of the bridge (30 s).
#[tokio::test]
async fn a_turn_goes_on_and_ends_with_its_receipt_while_logins_are_added_and_renewed() {
    use std::os::unix::fs::MetadataExt as _;

    let rig = Rig::new().await;
    let rules = rig.connect("rules").await;
    let doc = rules.doc_get("doc.rules.rules").await.unwrap().unwrap();
    let mut value = doc.value;
    value["accounts"]["added"] = json!({"host":HOST,"user":user(),"runtime":"codex"});
    value["mix"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"review","class":"standard",
            "models":[{"model":"model-a","accounts":["login","added"]}]}));
    rules
        .doc_update("doc.rules.rules", value, doc.revision)
        .await
        .unwrap();

    let logins_dir = rig.dir.path().join("bridge/logins");
    fs::create_dir_all(&logins_dir).unwrap();
    let put_login = |name: &str, text: &str| {
        let stage = logins_dir.join(format!(".tmp-{name}"));
        fs::write(&stage, text).unwrap();
        fs::rename(&stage, logins_dir.join(format!("{name}.toml"))).unwrap();
    };
    let entry = format!(
        "[login]\nruntime = 'codex'\nuser = '{}'\nlogin_dir = true\n",
        user()
    );
    put_login("login", &entry);
    let auth_dir = rig.dir.path().join("logins/login");
    let binding_dir = auth_dir.join("sessions/worker.review.demo.12.1");
    fs::create_dir_all(&binding_dir).unwrap();
    let auth_file = auth_dir.join("auth.json");
    fs::write(&auth_file, r#"{"token":"initial"}"#).unwrap();
    std::os::unix::fs::symlink(&auth_file, binding_dir.join("auth.json")).unwrap();
    let auth_before = fs::metadata(&auth_file).unwrap();

    let host_file = rig.dir.path().join("host.toml");
    let host_text = fs::read_to_string(&host_file).unwrap();
    let host_before = fs::metadata(&host_file).unwrap();

    let gate = rig.gate();
    let at_gate = rig.at_gate();
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut accounts = rig.events("accounts", "evt.bridge.account").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let mut receipts = rig.events("receipts", "evt.roles.receipt").await;

    let running = Program::start(&rig);
    next(&mut ups, |_| true).await;
    let initial = next(&mut accounts, |b| b["login"] == "login").await;
    assert_eq!(initial.body["account"], "7a3c9e1b2d44");

    let review = Seat::Worker {
        role: "review".into(),
        repo: "demo".into(),
        issue: 12,
    };
    let bind = json!({"worker":review,"number":1,"account":"login","model":"model-a",
        "host":HOST,"step":"dec-review-1"});
    let bound = rig.ask(&rig.coordinator, "req.bridge.bind", bind).await;
    assert_eq!(bound["state"], "done", "{bound}");

    let about = About {
        repo: Some("demo".into()),
        issue: Some(12),
        ..Default::default()
    };
    let body = json!({"text":"review"});
    let note = Draft::new("note.assign", body)
        .id("gated-receipt")
        .about(about);
    rig.coordinator.send_note_to(&review, note).await.unwrap();
    let turn_id = at_gate.await.unwrap();
    let turn_id = turn_id.trim().to_owned();
    next(&mut turns, |b| {
        b["phase"] == "started" && b["id"] == turn_id
    })
    .await;

    // While the turn is at its gate: add `added` and atomically replace `login`'s auth.json.
    fs::write(rig.dir.path().join("fingerprint.added"), "112233445566").unwrap();
    put_login("added", &entry);
    let renewed_auth = r#"{"token":"renewed-8b4d0f2c3e55"}"#;
    let staged_auth = auth_dir.join(".tmp-auth.json");
    fs::write(&staged_auth, renewed_auth).unwrap();
    fs::rename(&staged_auth, &auth_file).unwrap();
    let auth_after = fs::metadata(&auth_file).unwrap();
    let auth_id = (auth_after.dev(), auth_after.ino());
    assert_ne!(auth_id, (auth_before.dev(), auth_before.ino()));
    fs::write(rig.dir.path().join("fingerprint.login"), "8b4d0f2c3e55").unwrap();
    put_login("login", &entry);

    let mut saw_added = false;
    let mut saw_renewed = false;
    while !saw_added || !saw_renewed {
        let d = accounts.next().await.unwrap().unwrap();
        let ev = d.message.clone().unwrap();
        d.ack().await.unwrap();
        if ev.body["login"] == "added" && ev.body["account"] == "112233445566" {
            saw_added = true;
        }
        if ev.body["login"] == "login" && ev.body["account"] == "8b4d0f2c3e55" {
            saw_renewed = true;
        }
    }

    // host.toml was never rewritten or replaced.
    let host_after = fs::metadata(&host_file).unwrap();
    let after_id = (host_after.dev(), host_after.ino());
    assert_eq!(after_id, (host_before.dev(), host_before.ino()));
    assert_eq!(fs::read_to_string(&host_file).unwrap(), host_text);

    // Release the turn: it reads host.toml and its login file and ends with its receipt.
    fs::write(&gate, "go\n").unwrap();
    let receipt = next(&mut receipts, |_| true).await;
    assert_eq!(receipt.env.sender, format!("bridge.{HOST}"));
    assert_eq!(receipt.body["repo"], "demo");
    assert_eq!(receipt.body["members"][0]["verdict"], "clean");
    let ended = next(&mut turns, |b| b["phase"] == "ended" && b["id"] == turn_id).await;
    assert_eq!(ended.body["outcome"], "clean", "{}", ended.body);
    let read_host = fs::read_to_string(rig.dir.path().join("turn-host")).unwrap();
    assert_eq!(read_host, host_text);
    let read_login = fs::read_to_string(rig.dir.path().join("turn-login")).unwrap();
    assert_eq!(read_login, renewed_auth);
    assert!(running.stop().success());
}
