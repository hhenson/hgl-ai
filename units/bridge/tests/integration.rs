#![cfg(feature = "integration")]
//! The built program on a live hub with the contracts' rights: it starts from
//! the host file that install writes, answers health and serves one bound
//! worker. Scripts play `roles` and the seat adaptor. Paths are from the unit's
//! own directory, which a packed test has too (pack.sh).
use futures::StreamExt;
use hgl_ai_kit::{
    About, Answer, Clock, Deliveries, Draft, Hub, Message, UtcClock,
    hub::{Seat, nats::NatsHub},
    testing::{
        hub_process::OwnedDir,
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
const DOC: &str = "doc.bridge.seat.worker.impl.demo.12";
/// The build that the note `asks` makes the worker ask for, and its head.
const BUILD: &str = "20261217-000000-aaaaaa";
const HEAD: &str = "4f1c0b9a7e2d5c3b8a6f0e1d2c3b4a5968778695";

/// Keeps its request, says what it may do as roles does, and answers.
const ROLES: &str = r#"#!/usr/bin/env bash
request=$(cat "$3")
[[ $request =~ '"turn_id":"'([^'"']*) ]] && turn=${BASH_REMATCH[1]}
[[ $request =~ '"binding":{'[^}]*'"number":'([0-9]+) ]] && number=${BASH_REMATCH[1]}
session='"new"'
if [[ $request == *'"kind":"note.closed"'* ]]; then session='"none"'
elif [[ $request =~ '"binding":{'[^}]*'"session":' ]]; then session='"resume"'; fi
exec 3<> "/dev/tcp/${HGL_AI_NOTE_ENDPOINT/://}"
echo "{\"token\":\"$HGL_AI_NOTE_TOKEN\",\"prepared\":{\"turn_id\":\"$turn\",\"binding\":$number,\"writes\":false,\"start_head\":null,\"session\":$session}}" >&3
IFS= read -r reply <&3
exec 3>&-
[[ $reply == '{"accepted":'* ]] || exit 1
echo "$session" >> "DIR/sessions"
echo "$request" >> "DIR/requests"
if [ "$session" = '"none"' ]; then
  echo '{"outcome":"clean","messages":[]}'
elif [[ $request =~ '"notes":[{'.*'"id":"asks"' ]]; then
  echo '{"outcome":"clean","messages":[{"kind":"req.builder.run","body":{"id":"BUILD","repo":"demo","issue":12,"head":"HEAD_SHA","purpose":"iterate","unit":"demo"}}],"run":{"session":"saved-session","result_ok":true}}'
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
  echo '{"runtime":"codex","account":"7a3c9e1b2d44","host":"HOST","login":"'"$3"'","observed_at":"'"$now"'","collected_at":"'"$now"'","source_age_s":0,"buckets":[{"scope":"all","window":"5h","used_pct":12.5}]}' ;;
*)
  echo "$1" >> "DIR/adaptor"
  echo '{"forgotten":true}' ;;
esac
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

    fn stop(mut self) -> ExitStatus {
        let pid = i32::try_from(self.0.id()).unwrap();
        // SAFETY: the child is not reaped yet, so the pid is still its own.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        self.0.wait().unwrap()
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Rig {
    live: LaidOut,
    dir: OwnedDir,
    coordinator: NatsHub,
    operator: NatsHub,
}

impl Rig {
    async fn new() -> Self {
        let layout = Layout::read("../../contracts".as_ref()).unwrap();
        let bridge = format!("bridge.{HOST}");
        let units = [
            "builder",
            "coordinator",
            "operator",
            "rules",
            "state",
            &bridge,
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

        let dir = OwnedDir::new("bridge").unwrap();
        let at = dir.path().to_str().unwrap().to_owned();
        fs::create_dir(dir.path().join("bin")).unwrap();
        for (name, text) in [("roles", ROLES), ("seat-codex", ADAPTOR)] {
            let file = dir.path().join("bin").join(name);
            let text = text.replace("DIR", &at).replace("HOST", HOST);
            let text = text.replace("BUILD", BUILD).replace("HEAD_SHA", HEAD);
            fs::write(&file, text).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(dir.path().join("key"), live.credential(&bridge).render()).unwrap();
        let contracts = fs::canonicalize("../../contracts").unwrap();
        let file = format!(
            "[bridge]\nhost = '{HOST}'\nroles = '{at}/bin/roles'\ndata_dir = '{at}/bridge'\n\
             contracts = '{}'\n[bridge.hub]\nurl = '{}'\ncredential = '{at}/key'\n\
             [bridge.logins.login]\nuser = '{}'\nruntime = 'codex'\nlogin_dir = true\n\
             [install]\nbase = '{at}'\n[seat-codex]\nhost = '{HOST}'\n",
            contracts.display(),
            live.url(),
            user()
        );
        fs::write(dir.path().join("host.toml"), file).unwrap();
        let (coordinator, operator) = (connect("coordinator").await, connect("operator").await);
        Self {
            live,
            dir,
            coordinator,
            operator,
        }
    }

    fn command(&self) -> Command {
        let mut path = self.dir.path().join("bin").into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap());
        let mut command = Command::new(program());
        command
            .env("HGL_AI_HOST_FILE", self.dir.path().join("host.toml"))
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

    async fn connect(&self, unit: &str) -> NatsHub {
        self.live.connect(unit, Arc::new(UtcClock)).await.unwrap()
    }

    async fn note(&self, id: &str, kind: &str) {
        let about = About {
            repo: Some("demo".into()),
            issue: Some(12),
            ..Default::default()
        };
        let note = Draft::new(kind, json!({"text":"work"})).id(id).about(about);
        self.coordinator
            .send_note_to(&worker(), note)
            .await
            .unwrap();
    }

    fn lines(&self, name: &str) -> Vec<String> {
        let text = fs::read_to_string(self.dir.path().join(name)).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }
}

/// The user of this test, whose own login the bridge reads without install's
/// helper.
fn user() -> String {
    let out = Command::new("id").arg("-un").output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn worker() -> Seat {
    Seat::Worker {
        role: "impl".into(),
        repo: "demo".into(),
        issue: 12,
    }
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
async fn the_program_answers_health_and_serves_a_bound_worker_across_a_restart() {
    let rig = Rig::new().await;
    let mut ups = rig.events("ups", "evt.bridge.up").await;
    let mut turns = rig.events("turns", "evt.bridge.turn").await;
    let mut seats = rig.events("seats", "evt.bridge.seat").await;
    let mut accounts = rig.events("accounts", "evt.bridge.account").await;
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
    for name in ["seats", "settings", "programs", "login login"] {
        let check = checks.iter().find(|c| c["name"] == name);
        assert_eq!(check.unwrap()["level"], "ok", "{health}");
    }

    // One data directory has one bridge, and it does not wait for the place.
    let second = rig.command().output().unwrap();
    assert_eq!(second.status.code(), Some(1));
    let why = String::from_utf8(second.stderr).unwrap();
    assert!(why.contains("another bridge"), "{why}");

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
    let builder = rig.connect("builder").await;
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
