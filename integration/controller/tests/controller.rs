//! Control-seat turns and a bridge handover, from a coordinator's note to their end, through the
//! real bridge, roles, cap, state and rules (hgl-ai#3676). README.md says what is real,
//! what is played and why this is in no unit's suite. `run.sh` starts it.
use futures::StreamExt;
use hgl_ai_kit::{
    About, Answer, Deliveries, Draft, Hub, Message, UtcClock,
    hub::{Seat, nats::NatsHub},
    testing::layout::{LaidOut, Layout},
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
use tokio::process::Child;

#[path = "controller/roll.rs"]
mod roll;

const HOST: &str = "host-a";
const ACCOUNT: &str = "claude-a";
const MODEL: &str = "claude-opus-5-5";
const SEAT: &str = include_str!("controller/seat-claude.sh");
const TRIAGE_LOGIN: &str = "{\"fixture\":\"triage login\"}\n";
/// The units whose commands or programs a turn uses, each as install stages it, and the
/// name that its build gives the program.
const STAGED: [(&str, &str); 5] = [
    ("cap", "hgl-ai"),
    ("roles", "hgl-ai-roles"),
    ("rules", "hgl-ai-rules"),
    ("state", "hgl-ai-state"),
    ("tree", "tree"),
];

macro_rules! example {
    ($path:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!("../../../contracts/", $path))).unwrap()
    };
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A program that `run.sh` built.
fn built(unit: &str, name: &str) -> PathBuf {
    let dir = std::env::var_os("CONTROLLER_PROGRAMS").expect("run.sh sets CONTROLLER_PROGRAMS");
    Path::new(&dir).join(unit).join("debug").join(name)
}

fn put(path: &Path, text: &str, mode: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// A copy, and no link: cap grants the directory that the command tree is in.
fn stage(from: &Path, to: &Path) {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::copy(from, to).unwrap_or_else(|e| panic!("{}: {e}", from.display()));
}

/// The user of this test. The bridge starts a turn under its own login alone.
fn user() -> String {
    let out = Command::new("id").arg("-un").output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// The places of the test's host.
struct Place {
    root: PathBuf,
    /// The home of the seats' login, with the command tree where install has it.
    home: PathBuf,
    session: PathBuf,
}

impl Place {
    fn new(root: &Path, binding: &str) -> Self {
        let root = root.canonicalize().unwrap();
        Self {
            home: root.join("home"),
            session: root.join("login/sessions").join(binding),
            root,
        }
    }

    fn tree(&self) -> PathBuf {
        self.home.join(".local/bin/v3")
    }

    fn host_file(&self) -> PathBuf {
        self.root.join("bridge/host.toml")
    }

    fn key(&self, unit: &str) -> PathBuf {
        self.root.join(unit).join("hub.key")
    }

    /// Where the launcher of roles keeps the bridge's token of the turn, for the test.
    fn token(&self) -> PathBuf {
        self.root.join("bridge/token")
    }

    /// The commands that a turn finds, the played adaptor among them.
    fn install(&self) {
        let tree = self.tree();
        stage(&built("cli", "hgl-ai"), &tree.join("bin/hgl-ai"));
        for (unit, name) in STAGED {
            let to = tree.join("units").join(unit);
            stage(
                &built(unit, name),
                &to.join("bin").join(format!("hgl-ai-{unit}")),
            );
            let manifest = repository().join("units").join(unit).join("unit.toml");
            stage(&manifest, &to.join("unit.toml"));
        }
        let path = |path: PathBuf| path.to_str().unwrap().to_owned();
        let seat = SEAT
            .replace("@SESSION@", &path(self.session.clone()))
            .replace("@HOST_FILE@", &path(self.host_file()))
            .replace("@HOST@", HOST)
            .replace("@KEY@", &path(self.key("bridge")))
            .replace("@TOKEN@", &path(self.token()));
        put(&tree.join("bin/seat-claude"), &seat, 0o755);
        // The real program, once the test knows what the run must not find.
        let roles = format!(
            "#!/bin/sh\numask 077\nprintf %s \"$HGL_AI_NOTE_TOKEN\" >'{}'\n\
             if [ \"$1\" = turn ]; then echo $$ >'{}'; fi\nexec '{}' \"$@\"\n",
            path(self.token()),
            path(self.root.join("bridge/roles.pid")),
            path(tree.join("units/roles/bin/hgl-ai-roles")),
        );
        put(&self.root.join("bridge/roles"), &roles, 0o755);
    }

    fn prepare_triage(&self) {
        // Cap must grant the login file outside the turn's writable session.
        let login = self.root.join("login/.credentials.json");
        put(&login, TRIAGE_LOGIN, 0o600);
        fs::create_dir_all(&self.session).unwrap();
        std::os::unix::fs::symlink(login, self.session.join(".credentials.json")).unwrap();

        self.prepare_repo();
    }

    // Roles fetches main from the origin of the shared clone before launching the seat.
    fn prepare_repo(&self) {
        let clones = self.root.join("work/clones");
        fs::create_dir_all(&clones).unwrap();
        let origin = self.root.join("demo.git");
        fs::create_dir(&origin).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .current_dir(dir)
                .env_clear()
                .env("PATH", "/usr/local/bin:/usr/bin:/bin")
                .env("HOME", &self.home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&origin, &["init", "--quiet", "--initial-branch=main"]);
        git(
            &origin,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "Fixture main",
            ],
        );
        git(
            &clones,
            &[
                "clone",
                "--quiet",
                "--bare",
                origin.to_str().unwrap(),
                "demo",
            ],
        );
    }

    /// The host file and the key of a service, and the service with nothing of this
    /// test's own environment.
    fn serve(
        &self,
        unit: &str,
        program: &Path,
        hub: &LaidOut,
        identity: &str,
        more: &str,
    ) -> Child {
        let key = self.key(unit);
        put(&key, &hub.credential(identity).render(), 0o600);
        let file = self.root.join(unit).join("host.toml");
        let text = format!(
            "[{unit}.hub]\nurl = '{}'\ncredential = '{}'\n{more}",
            hub.url(),
            key.display()
        );
        put(&file, &text, 0o600);
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join(format!("{unit}.log")))
            .unwrap();
        tokio::process::Command::new(program)
            .arg("serve")
            .env_clear()
            .env("HOME", &self.home)
            .env("USER", user())
            .env("TMPDIR", std::env::temp_dir())
            .env("HGL_AI_HOST_FILE", file)
            .env(
                "PATH",
                format!("{}/bin:/usr/local/bin:/usr/bin:/bin", self.tree().display()),
            )
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    /// What the run wrote under this name.
    fn said(&self, name: &str) -> String {
        let bytes = fs::read(self.session.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn exit(&self, name: &str) -> i32 {
        self.said(&format!("{name}.exit")).trim().parse().unwrap()
    }

    /// The JSON of a command that succeeded.
    fn result(&self, name: &str) -> Value {
        assert_eq!(self.exit(name), 0, "{}", self.said(&format!("{name}.err")));
        serde_json::from_str(&self.said(&format!("{name}.out"))).unwrap()
    }

    /// Why a command failed.
    fn refused(&self, name: &str) -> String {
        assert_ne!(self.exit(name), 0, "{}", self.said(&format!("{name}.out")));
        self.said(&format!("{name}.err"))
    }
}

/// Prints the services' logs unless the test came to its end.
struct Logs(PathBuf, bool);

impl Drop for Logs {
    fn drop(&mut self) {
        if self.1 {
            return;
        }
        for unit in ["rules", "state", "bridge"] {
            let text = fs::read_to_string(self.0.join(format!("{unit}.log"))).unwrap_or_default();
            eprintln!("--- {unit}.log\n{text}");
        }
    }
}

/// Every event of the hub in its order, with those that were read.
struct Events(Deliveries, Vec<Message>);

impl Events {
    async fn until(&mut self, kind: &str, wanted: impl Fn(&Value) -> bool) -> Message {
        loop {
            let delivery = self.0.next().await.unwrap().unwrap();
            delivery.ack().await.unwrap();
            let m = delivery.message.unwrap();
            eprintln!("{} {}", m.place.seq, m.env.kind);
            self.1.push(m.clone());
            if m.env.kind == kind && wanted(&m.body) {
                return m;
            }
        }
    }
}

/// The first state of a document that `wanted` takes.
async fn document(hub: &NatsHub, name: &str, wanted: impl Fn(&Value) -> bool) -> Value {
    eprintln!("waiting for {name}");
    let mut states = hub.doc_watch(name).await.unwrap();
    loop {
        let doc = states.next().await.unwrap().unwrap();
        if wanted(&doc.value) {
            return doc.value;
        }
    }
}

async fn ask(hub: &NatsHub, kind: &str, body: Value) -> Value {
    eprintln!(
        "waiting for {kind} {}",
        body["key"].as_str().or(body["step"].as_str()).unwrap_or("")
    );
    let until = hub.clock().now() + Duration::from_secs(60);
    match hub.request(Draft::new(kind, body), until).await.unwrap() {
        Answer::Reply(m) => m.body,
        Answer::NoAnswer { .. } => panic!("no answer to {kind}"),
    }
}

fn about(example: &Value) -> About {
    serde_json::from_value(example["env"]["about"].clone()).unwrap()
}

#[tokio::test]
async fn a_controller_s_turn_reads_the_status_and_changes_a_rule() {
    rehearse("controller", "controller-demo-12.1").await;
}

#[tokio::test]
async fn a_triage_turn_reads_its_login_and_ends_cleanly() {
    rehearse("triage", "triage.1").await;
}

async fn rehearse(role: &str, binding: &str) {
    let dir = tempfile::tempdir().unwrap();
    let place = Place::new(dir.path(), binding);
    let mut logs = Logs(place.root.clone(), false);
    place.install();

    // The hub gives each identity what its hub.toml and its unit.toml say, and no more.
    let tree = repository();
    let layout = Layout::read_with_units(&tree.join("contracts"), &tree.join("units")).unwrap();
    let bridge_id = format!("bridge.{HOST}");
    let identities = [
        "rules",
        "state",
        "forge",
        "coordinator",
        "operator",
        &bridge_id,
    ];
    let hub = LaidOut::start(&layout, &identities).await;
    let connect = async |who: &str| hub.connect(who, Arc::new(UtcClock)).await.unwrap();
    let operator = connect("operator").await;
    let all = operator.consume("observe", &["evt.>".into()]).await;
    let mut events = Events(all.unwrap(), Vec::new());

    let program = |unit: &str| place.tree().join(format!("units/{unit}/bin/hgl-ai-{unit}"));
    let mut rules = place.serve("rules", &program("rules"), &hub, "rules", "");
    let mut state = place.serve("state", &program("state"), &hub, "state", "");
    let root = place.root.display();
    let more = format!(
        "[bridge]\nhost = '{HOST}'\nroles = '{root}/bridge/roles'\ndata_dir = '{root}/bridge/data'\n\
         [bridge.logins.{ACCOUNT}]\nuser = '{}'\nruntime = 'claude'\nlogin_dir = true\n\
         [tree]\nhost = '{HOST}'\nwork_root = '{root}/work'\nclone_url = '{root}/{{repo}}.git'\n\
         [roles]\nturn_gib = 2\nauthor_cargo = {{ demo = false }}\n",
        user()
    );
    fs::create_dir(place.root.join("work")).unwrap();
    if role == "impl" {
        place.prepare_repo();
        roll::install(&place);
    } else if role == "triage" {
        place.prepare_triage();
    }
    let start = || {
        place.serve(
            "bridge",
            &built("bridge", "hgl-ai-bridge"),
            &hub,
            &bridge_id,
            &more,
        )
    };

    let mut bridge = start();
    let turn = async {
        // The operator's rules. An account needs the bridge's report of its login.
        let login = format!("doc.rules.login.{HOST}.{ACCOUNT}");
        document(&operator, &login, |v| v["signed_in"] == true).await;
        if role == "impl" {
            let forge = connect("forge").await;
            for issue in [12, 13] {
                open_issue(&forge, issue).await;
                document(&operator, &format!("doc.state.thread.demo.{issue}"), |v| {
                    v["issue"] == issue
                })
                .await;
            }
            roll::handover(
                &place,
                &operator,
                &connect("coordinator").await,
                &mut events,
                &mut bridge,
                start,
            )
            .await;
            return;
        }
        for (key, value) in [
            ("models", json!({MODEL: {"family": "claude"}})),
            (
                "accounts",
                json!({ACCOUNT: {"host": HOST, "user": user(), "runtime": "claude"}}),
            ),
            (
                "seat",
                json!([{"name": role, "role": role, "model": MODEL,
                    "account": ACCOUNT}]),
            ),
            ("tasks_in_hand", json!(3)),
        ] {
            let body = json!({"key": key, "value": value, "by": "lead", "reason": "set up"});
            let reply = ask(&operator, "req.rules.set", body).await;
            assert_eq!(reply["state"], "done", "{key}: {reply}");
        }

        if role == "triage" {
            triage(&place, &connect("coordinator").await, &mut events).await;
            return;
        }

        // The task, and the coordinator's escalation of it.
        let trigger = open_issue(&connect("forge").await, 12).await;
        let mut decided = example!(
            "coordinator/evt.coordinator.decision.v2.examples/ok/escalate-review-route.json"
        );
        decided["body"]["trigger"] = json!(trigger);
        let reason = decided["body"]["reason"].as_str().unwrap().to_owned();
        let coordinator = connect("coordinator").await;
        let decision = Draft::new("evt.coordinator.decision", decided["body"].take())
            .id(decided["env"]["id"].as_str().unwrap())
            .v(2)
            .about(about(&decided));
        coordinator.publish(decision).await.unwrap();
        // As the controller reads it: state has folded the decision.
        document(&operator, "doc.state.task.demo.12", |v| {
            v["state"]["detail"] == *reason
        })
        .await;

        // From here on, each request that reaches the hub.
        let mut asked = hub.admin_client().subscribe("req.>").await.unwrap();
        hub.admin_client().flush().await.unwrap();
        let mut note = example!("roles/note.escalate.v1.examples/ok/review-route.json");
        let id = note["env"]["id"].as_str().unwrap().to_owned();
        let draft = Draft::new("note.escalate", note["body"].take())
            .id(&id)
            .about(about(&note));
        coordinator.send_note("controller", draft).await.unwrap();
        let ended = events
            .until("evt.bridge.turn", |b| b["phase"] != "started")
            .await;
        let seat = json!({"kind": "topic", "name": "controller", "repo": "demo", "issue": 12});
        assert_eq!(ended.body["outcome"], "clean", "{}", ended.body);
        assert_eq!(ended.body["role"], "controller");
        assert_eq!(ended.body["seat"], seat);
        assert_eq!(ended.body["notes"][0]["id"], *id);

        // 1. The status has the task, and the task's own has its escalation. While the turn
        // runs, neither has the reason: README.md, "Not covered".
        let status = place.result("status");
        let [task] = status["tasks"].as_array().unwrap().as_slice() else {
            panic!("{status}");
        };
        assert_eq!(
            (&task["repo"], &task["issue"]),
            (&json!("demo"), &json!(12))
        );
        assert_eq!(place.exit("task"), 0, "{}", place.said("task.err"));
        let lines = place.said("task.out");
        assert!(
            lines.contains("evt.coordinator.decision applied escalate"),
            "{lines}"
        );
        // The turn decided nothing, so after it the task waits for the owner as before.
        let after = document(&operator, "doc.state.task.demo.12", |v| {
            v["folded"]["place"].as_u64() >= Some(ended.place.seq)
        })
        .await;
        assert_eq!(after["waits"]["on"], "owner", "{after}");
        assert_eq!(after["waits"]["detail"], *reason, "{after}");

        // 2. The rule is changed, under the name of the controller's seat.
        let set = place.result("set");
        assert_eq!(set["state"], "changed", "{set}");
        let changed = |m: &&Message| {
            m.env.kind == "evt.rules.changed" && m.body["revision"] == set["revision"]
        };
        let changed = events.1.iter().find(changed).expect("the change's event");
        let seat: Seat = serde_json::from_value(seat).unwrap();
        assert_eq!(changed.body["by"], *seat.written(), "{}", changed.body);
        assert_eq!(changed.body["keys"], json!(["tasks_in_hand"]));

        // 3. The review policy is not the controller's to set, and nothing changed since.
        let why = place.refused("review");
        let only = "only the owner and the operator may set review";
        assert!(why.contains(only), "{why}");
        let now = operator.doc_get("doc.rules.rules").await.unwrap().unwrap();
        assert_eq!(json!(now.revision), set["revision"]);
        assert_eq!(now.value["tasks_in_hand"], 7);

        // 4. The override went no further than roles. A request of the test's own is last,
        // so none that the turn sent can still be on its way.
        let why = place.refused("override");
        let not = "the role controller may not send req.state.override";
        assert!(why.contains(not), "{why}");
        ask(&operator, "req.rules.health", json!({})).await;
        let mut sent = Vec::new();
        while let Some(request) = asked.next().await {
            if request.subject.as_str() == "req.rules.health" {
                break;
            }
            sent.push(request.subject.to_string());
        }
        assert_eq!(sent, ["req.rules.set", "req.rules.set"]);

        no_secret(&place, bridge.id().unwrap());
    };
    // Only a hang guard: nothing above depends on a time.
    let guard = std::env::var("CONTROLLER_GUARD").map_or(300, |s| s.parse().unwrap());
    tokio::select! {
        () = turn => logs.1 = true,
        () = tokio::time::sleep(Duration::from_secs(guard)) => panic!("no end in {guard} s"),
        ended = rules.wait() => panic!("rules ended: {ended:?}"),
        ended = state.wait() => panic!("state ended: {ended:?}"),
    }
    let _ = bridge.start_kill();
}

async fn open_issue(forge: &NatsHub, number: u64) -> u64 {
    let mut opened = example!("forge/evt.forge.issue.v1.examples/ok/opened-with-text.json");
    opened["body"]["number"] = json!(number);
    let issue = Draft::new("evt.forge.issue", opened["body"].take()).about(about(&opened));
    forge.publish(issue).await.unwrap().place.seq
}

async fn triage(place: &Place, coordinator: &NatsHub, events: &mut Events) {
    let mut note = example!("roles/note.triage.v1.examples/ok/daily.json");
    let id = note["env"]["id"].as_str().unwrap().to_owned();
    let draft = Draft::new("note.triage", note["body"].take())
        .id(&id)
        .about(about(&note));
    coordinator.send_note("triage", draft).await.unwrap();

    let seat = json!({"kind": "control", "name": "triage"});
    let ended = events
        .until("evt.bridge.turn", |body| {
            body["seat"] == seat && body["phase"] != "started"
        })
        .await;
    assert_eq!(ended.body["outcome"], "clean", "{}", ended.body);
    assert_eq!(ended.body["phase"], "ended");
    assert_eq!(ended.body["role"], "triage");
    assert_eq!(ended.body["notes"][0]["id"], *id);
    assert_eq!(place.said("login.out"), TRIAGE_LOGIN);
}

/// The run looked for the hub's credential and for the bridge's token. Nothing here
/// prints what it found.
fn no_secret(place: &Place, bridge: u32) {
    let key = fs::read_to_string(place.key("bridge")).unwrap();
    let (_, seed) = key.split_once("seed = \"").unwrap();
    let (seed, _) = seed.split_once('"').unwrap();
    let token = fs::read_to_string(place.token()).unwrap();
    assert!(seed.len() > 40 && token.len() > 20, "nothing to look for");
    for name in ["env", "arguments", "prompt", "host.out", "self.out"] {
        let found = place.said(name);
        assert!(!found.contains(seed), "the hub's credential is in {name}");
        assert!(!found.contains(&token), "the bridge's token is in {name}");
    }
    // It has a token of its own. On Linux cap grants a private snapshot of the
    // host file, leaving the bridge's live file outside the sandbox (hgl-ai#5694).
    assert!(place.said("env").contains("HGL_AI_NOTE_TOKEN="));
    for name in ["host", "key", "token"] {
        assert_ne!(place.exit(name), 0, "the run could read {name}");
        assert!(place.said(&format!("{name}.out")).is_empty());
    }
    // The bridge's token is in the environment of roles, a process of the same user.
    assert_eq!(place.exit("self"), 0);
    let parents = place.said("parents");
    let bridge = format!("{bridge} closed");
    assert!(parents.lines().any(|line| line == bridge), "{parents}");
    assert!(
        parents.lines().all(|line| line.ends_with(" closed")),
        "{parents}"
    );
}
