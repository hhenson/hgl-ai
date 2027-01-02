// The contract harness and its process cases share the player fixtures.
use hgl_ai_bridge::{Bridge, Login, Options, Played, PlayedCommand, Tuning};
use hgl_ai_kit::{
    self as kit, Clock, Draft, Message, Place, Running,
    hub::memory::{Ev, MemoryHub},
    testing::{
        command_player::CommandPlayer,
        contract,
        player::{Fixtures, PLAYED_HOST, Player, UnitToml},
    },
};
#[cfg_attr(not(feature = "integration"), allow(dead_code, unused_imports))]
use replies::{builder_wrote, direct_wrote, ready_pass, tester_wrote};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

kit::command_player_test!();

#[path = "contracts/bounds.rs"]
#[cfg_attr(not(feature = "integration"), allow(dead_code, unused_imports))]
mod bounds;
#[path = "contracts/mend.rs"]
mod mend;
#[path = "contracts/outage.rs"]
#[cfg_attr(not(feature = "integration"), allow(dead_code, unused_imports))]
mod outage;
#[path = "support/paging.rs"]
mod paging;
#[path = "contracts/place.rs"]
mod place;
#[path = "contracts/replies.rs"]
#[cfg_attr(not(feature = "integration"), allow(dead_code, unused_imports))]
mod replies;
#[cfg_attr(not(feature = "integration"), allow(dead_code, unused_imports))]
mod scope;
#[cfg(feature = "integration")]
#[path = "../integration/stand_ins.rs"]
mod stand_ins;
#[path = "contracts/standby.rs"]
#[cfg_attr(not(feature = "integration"), allow(dead_code, unused_imports))]
mod standby;
#[path = "contracts/triage.rs"]
#[cfg_attr(not(feature = "integration"), allow(dead_code, unused_imports))]
mod triage;
#[path = "contracts/workers.rs"]
#[cfg_attr(not(feature = "integration"), allow(dead_code, unused_imports))]
mod workers;

const BOOT_ID: &str = "played-boot";
const RULES: &str = "doc.rules.rules";
const SEAT: &str = "doc.bridge.seat.control.desk";
const TOPIC: &str = "doc.bridge.seat.topic.desk.demo.12";
const CLEAN: &str = "control-seat-topic.json";
fn contracts() -> PathBuf {
    // From the unit's own directory, which a packed test has too (pack.sh).
    PathBuf::from("../../contracts")
}
fn unit() -> UnitToml {
    UnitToml::load(Path::new("unit.toml")).unwrap()
}
fn rules(holds: Value) -> Value {
    json!({"accounts":{"login":{"host":PLAYED_HOST,"user":own(),"runtime":"codex"}},
        "models":{"model-a":{"family":"gpt"}},
        "seat":[{"name":"desk","role":"designer","model":"model-a","account":"login"}],
        "dispatch_hold":{"holds":holds}})
}

/// The user of every login here: a turn runs under the bridge's own only.
fn own() -> String {
    played_user().unwrap_or_else(|| hgl_ai_bridge::own_user().unwrap())
}

/// The user that the bridge of a gate test runs as. The integration tier looks it up.
fn played_user() -> Option<String> {
    (!cfg!(feature = "integration")).then(|| "played-user".into())
}

/// The text of a task, as state folds it: a new session starts from it.
fn thread(issue: u64) -> Value {
    json!({"repo":"demo","issue":issue,"parts":1,
        "issue_text":{"title":"Fix drain","author":"owner"},"comments":[],
        "folded":{"place":1,"id":format!("issue-{issue}")}})
}

fn hold() -> Value {
    json!({"id":7,"by":"operator","reason":"maintenance","at":"20261219T120000Z","host":PLAYED_HOST,"seats":["desk"]})
}

/// What a gate test plays for each command that the bridge would start: none is there.
/// The integration tier has the real ones. `turns` counts the turns that it would start.
fn no_command(turns: &std::sync::Arc<AtomicUsize>) -> Option<PlayedCommand> {
    let turns = turns.clone();
    let none = move |command: &str, _: &Value| {
        if command == "turn" {
            turns.fetch_add(1, Ordering::Relaxed);
        }
        Err(std::io::ErrorKind::NotFound.into())
    };
    (!cfg!(feature = "integration")).then(|| std::sync::Arc::new(none) as PlayedCommand)
}

/// What the adaptor of each login says: signed in, with figures that stay young
/// enough however far a test moves the clock, or what the file `usage.<login>`
/// in `dir` has. With a file `native` it keeps no login directory.
fn reads(dir: PathBuf) -> Played {
    std::sync::Arc::new(move |host, login, words| {
        if words[0] == "describe" {
            let available = !dir.join("native").exists();
            return (
                0,
                json!({"runtime":login.runtime,"login_dir":{"available":available},"proven":[]}),
            );
        }
        let name = words[2];
        if let Ok(said) = std::fs::read(dir.join(format!("usage.{name}"))) {
            let said: Value = serde_json::from_slice(&said).unwrap();
            return (i32::from(said.get("code").is_some()), said);
        }
        let figures = json!({"runtime":login.runtime,"account":"7a3c9e1b2d44","host":host,
            "login":name,"observed_at":"20261217T000000Z","collected_at":"20261217T000004Z",
            "source_age_s":4,"buckets":[{"scope":"all","window":"5h","used_pct":12.5}]});
        (0, figures)
    })
}

/// The two logins that the rules of these tests name.
fn logins() -> std::collections::BTreeMap<String, Login> {
    let login = |runtime: &str| Login {
        runtime: runtime.into(),
        user: own(),
        login_dir: true,
    };
    [("login", "codex"), ("other", "claude")]
        .map(|(name, runtime)| (name.to_owned(), login(runtime)))
        .into()
}

/// The options of the bridge of another host.
fn on(opts: &Options, host: &str) -> Options {
    Options {
        host: host.into(),
        ..opts.clone()
    }
}

/// The scripted forge has the writer's commit. No turn holds a tree.
fn no_claims(words: &[&str]) -> (i32, Value) {
    if words[0] == "verify-head" {
        return (0, freeing(words));
    }
    if words[0] != "free" {
        return (1, json!({"error":"not played","code":"tree"}));
    }
    (0, json!({"key":freeing(words)["key"],"freed":false}))
}

/// The request file of a tree command.
fn freeing(words: &[&str]) -> Value {
    assert_eq!((words[1], words[3]), ("--request", "--json"));
    serde_json::from_slice(&std::fs::read(words[2]).unwrap()).unwrap()
}

fn options(dir: &Path, roles: PathBuf) -> Options {
    Options {
        host: PLAYED_HOST.into(),
        roles,
        data_dir: dir.into(),
        staged: None,
        tree: None,
        models: Default::default(),
        adaptors: Default::default(),
        tuning: Tuning {
            usage_age_s: u32::MAX,
            ..Default::default()
        },
        hub: None,
        logins: logins(),
        file: None,
        played: Some(reads(dir.into())),
        played_tree: Some(std::sync::Arc::new(no_claims)),
        played_command: no_command(&Default::default()),
        played_user: played_user(),
    }
}

const END_WAIT: &str = "bridge/req.bridge.run.v1.examples/ok/end-wait.json";

fn worker_wait() -> Value {
    serde_json::from_slice(&std::fs::read(contracts().join(END_WAIT)).unwrap()).unwrap()
}

fn copy_fixtures(src: &Path, dst: &Path) {
    std::fs::create_dir(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let target = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_fixtures(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}
/// The documents that the ok examples of the bridge's requests act on: a
/// worker that waits on a build here, and one whose turn a dead host left.
fn seeded() -> Vec<(&'static str, Value)> {
    let end_wait = worker_wait();
    let wait = &end_wait["body"]["wait"];
    let turn = "20261219T120000Z-host-a-impl-demo-18-1-1";
    let displaced = json!({"kind":"worker","role":"impl","repo":"demo","issue":18});
    let start = json!({"phase":"started","id":turn,"host":"host-a","seat":displaced,
        "role":"implementor","family":"claude","started_at":"20261219T120000Z","can_write":true,
        "notes":[{"id":"note-1801-7c1e"}],"task":{"repo":"demo","issue":18},"binding":1});
    vec![
        (
            "doc.bridge.seat.worker.debug.demo.12",
            json!({"seat":wait["seat"],"repo":"demo","issue":12,
                "asks":[{"kind":"build","id":wait["ask"],"task":wait["task"]}],
                "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
                    "level":"task-only","proven":false,"step":"seeded"}]}),
        ),
        (
            "doc.bridge.seat.worker.impl.demo.18",
            json!({"seat":displaced,"repo":"demo","issue":18,
                "bindings":[{"number":1,"host":"host-a","account":"claude-a",
                    "model":"claude-opus-5-5","level":"task-only","proven":true,"step":"seeded"}],
                "turn":{"id":turn,"started_at":"20261219T120000Z","notes":["note-1801-7c1e"],
                    "end_id":"evt-1811-7c1e","binding":1,"start":start}}),
        ),
    ]
}

fn worker(role: &str, issue: u64) -> Value {
    json!({"kind":"worker","role":role,"repo":"demo","issue":issue})
}

/// The body of an event's example, by its file.
fn example(file: &str) -> Value {
    let text = std::fs::read(contracts().join("bridge").join(file)).unwrap();
    serde_json::from_slice::<Value>(&text).unwrap()["body"].clone()
}

/// What the ok overrides act on: notes to a worker of another host, and the end
/// of a turn that wrote. The example of `drop` names a note's document at
/// revision 2 and that of `move` one at 3, so these are the bucket's first.
async fn seed_ways(hub: &dyn kit::Hub, sender: &dyn kit::Hub) -> kit::hub::Result<()> {
    // A seat that no example binds.
    let seat = worker("test", 12);
    let mut end = example("evt.bridge.turn.v2.examples/ok/ended.json");
    end["seat"] = seat.clone();
    hub.doc_create(
        "doc.bridge.seat.worker.test.demo.12",
        json!({"seat":seat,"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":"host-a","account":"claude-a",
                "model":"claude-opus-5-5","level":"task-only","proven":true,"step":"seeded"}],
            "turns":[{"id":"evt-0012-7c1e","body":end,"model_ran":true,"published":true}]}),
    )
    .await?;
    let to = worker("impl", 18);
    let seat = serde_json::from_value(to.clone()).unwrap();
    for id in ["note-0012-7c1e", "note-0011-7c1e", "note-0013-7c1e"] {
        let draft = Draft::new("note.said", json!({"text":"work"})).id(id);
        sender.send_note_to(&seat, draft).await?;
        if id != "note-0013-7c1e" {
            let name = format!("doc.bridge.note.{id}");
            hub.doc_create(&name, json!({"note":id,"seat":to})).await?;
        }
    }
    // Each is by the contract, and the bridge's own reader refuses its event.
    for (_, seat) in unread_seats() {
        let parts: kit::hub::Seat = serde_json::from_value(seat.clone()).unwrap();
        let mut doc = json!({"seat":seat,"events":[{}]});
        if seat["kind"] != "control" {
            doc["repo"] = seat["repo"].clone();
            doc["issue"] = seat["issue"].clone();
            doc["bindings"] = json!([]);
        }
        let name = format!("doc.bridge.seat.{}", parts.key().unwrap());
        hub.doc_create(&name, doc).await?;
    }
    Ok(())
}

/// The seats that the ok examples of `seat-renew` name, by their files.
fn unread_seats() -> Vec<(PathBuf, Value)> {
    let dir = contracts().join("bridge/override.bridge.v2.examples/ok");
    let files = ["control", "long-key", "topic", "worker"];
    files
        .map(|name| {
            let file = dir.join(format!("seat-renew-{name}.json"));
            let asked: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            let item = &asked["body"]["item"];
            let seat = match item["id"].as_str() {
                Some(key) => json!(kit::hub::Seat::from_key(key).unwrap()),
                None => item["seat"].clone(),
            };
            (file, seat)
        })
        .into()
}

/// The accounts and the mix that the ok binds name.
fn example_rules() -> Value {
    let mut rules = rules(json!([]));
    for (name, host, runtime) in [
        ("claude-a", "host-a", "claude"),
        ("claude-b", "host-b", "claude"),
        ("kimi-a", "host-a", "kimi"),
    ] {
        rules["accounts"][name] = json!({"host":host,"user":own(),"runtime":runtime});
    }
    let seats = rules["seat"].as_array_mut().unwrap();
    seats.push(
        json!({"name":"controller","role":"controller","model":"claude-opus-5-5",
        "account":"claude-a"}),
    );
    rules["models"] = json!({"model-a":{"family":"gpt"},"claude-opus-5-5":{"family":"claude"},
        "kimi-code/k3.1-pro":{"family":"kimi"}});
    rules["mix"] = json!([{"role":"impl","class":"standard","models":[
        {"model":"claude-opus-5-5","accounts":["claude-a","claude-b"]},
        {"model":"claude-opus-5-5","accounts":["claude-a"],"effort":"xhigh"},
        {"model":"kimi-code/k3.1-pro","accounts":["kimi-a"]}]}]);
    rules
}

/// The contracts, at `to`, with the ok overrides of a tree about one of the played host:
/// a bridge refuses a tree of another host. The second version's have the ways that it adds,
/// on this host and at the revisions of [`seed_ways`]: the first's are played already.
fn with_trees_here(to: PathBuf) -> PathBuf {
    scope::copy(&std::fs::canonicalize(contracts()).unwrap(), &to);
    let of = "bridge/override.bridge.v1.examples";
    std::fs::remove_file(to.join(of)).unwrap();
    copy_fixtures(&contracts().join(of), &to.join(of));
    for way in ["tree-remove", "tree-set-branch"] {
        let file = to.join(of).join(format!("ok/{way}.json"));
        let mut asked: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        asked["body"]["item"] = json!({"id":format!("{PLAYED_HOST}=demo=12"),"host":PLAYED_HOST});
        std::fs::write(&file, asked.to_string()).unwrap();
    }
    let of = "bridge/override.bridge.v2.examples";
    std::fs::remove_file(to.join(of)).unwrap();
    copy_fixtures(&contracts().join(of), &to.join(of));
    let ok = to.join(of).join("ok");
    std::fs::remove_dir_all(&ok).unwrap();
    std::fs::create_dir(&ok).unwrap();
    for (n, (file, _)) in unread_seats().into_iter().enumerate() {
        let mut asked: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        asked["body"]["item"]["host"] = json!(PLAYED_HOST);
        asked["body"]["item"]["at"] = json!(4 + n);
        std::fs::write(ok.join(file.file_name().unwrap()), asked.to_string()).unwrap();
    }
    to
}

/// State's row of the pull request that the ok `ready` names, open at its head.
fn ready_pull() -> Value {
    let asked = example("override.bridge.v1.examples/ok/ready.json");
    let item = &asked["item"];
    json!({"repo":item["repo"],"number":item["pr"],"head":item["head"],
        "task":{"repo":item["repo"],"issue":item["issue"]},"folded":{"place":1,"id":"pr-44"}})
}

#[tokio::test(start_paused = true)]
async fn service() {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = options(dir.path(), "roles".into());
    let tree: hgl_ai_bridge::PlayedTree =
        std::sync::Arc::new(|words| (0, json!({"tree":words[1]})));
    opts.played_tree = Some(tree);
    let sender = std::sync::OnceLock::new();
    let mut report = contract::service_with(
        &[with_trees_here(dir.path().join("contracts"))],
        Path::new("unit.toml"),
        |p| {
            p.fixtures = Fixtures::new()
                .doc("doc.rules.v2", "rules", example_rules())
                .doc("doc.state.pr.v1", "demo.44", ready_pull());
            sender.set(p.connect(&p.identity("builder"))).ok().unwrap();
        },
        |hub| async {
            seed_ways(&*hub, &**sender.get().unwrap()).await?;
            for (name, value) in seeded() {
                hub.doc_create(name, value).await?;
            }
            let boot = hub.clock().now();
            Bridge::start(hub, opts, boot, Some(BOOT_ID.into())).await
        },
    )
    .await;
    // The bridge reads these by their places, as `seat-renew` needs them, and follows none.
    let by_place = "bridge consumes evt.coordinator.decision.v2 but reads no subject of it";
    report.findings.retain(|found| found != by_place);
    // The kit looks at the service's own reader alone. Each control seat reads the ticks by a
    // reader of its own, from the first note that waits for one (tests/contracts/gather.rs).
    // The seat loop reads wrong-branch Ready refusals directly on its own durable reader.
    for own in [
        "bridge consumes evt.scheduler.tick.v1 but reads no subject of it",
        "bridge consumes evt.forge.refused.v1 but reads no subject of it",
    ] {
        let found = report.findings.len();
        report.findings.retain(|finding| finding != own);
        assert_eq!(report.findings.len() + 1, found, "{own}");
    }
    // The seat here is a designer's, and a wake is for the deputy alone: each is refused.
    let wakes = contracts().join("roles/note.wake.v1.examples/ok");
    let found = report.findings.len();
    report.findings.retain(|finding| {
        !(finding.contains("/note.wake.v1.examples/ok/")
            && finding.ends_with("bridge refuses a note it takes by its envelope"))
    });
    let refused = found - report.findings.len();
    assert_eq!(refused, std::fs::read_dir(wakes).unwrap().count());
    report.assert_clean();
    for file in ["end-wait.json", "seat-renew-long-key.json"] {
        assert!(report.played.iter().any(|f| f.ends_with(file)), "{file}");
    }
}

fn demo() -> kit::About {
    kit::About {
        repo: Some("demo".into()),
        issue: Some(12),
        ..Default::default()
    }
}

/// What the end of a turn says where the host could not start its command.
const NOT_STARTED: &str = "the turn's command did not start";

/// The failure reason where a turn ended because the host could not start its command.
fn not_started(hub: &MemoryHub) -> Option<String> {
    let stored = hub.stored().into_iter();
    for turn in stored.filter(|s| s.subject == "evt.bridge.turn") {
        let Ok(turn) = turn.decode() else {
            continue;
        };
        if turn.body["phase"] == "failed"
            && turn.body["ending"]["kind"] == "crashed"
            && let Some(error) = turn.body["error"].as_str()
            && error.starts_with(NOT_STARTED)
        {
            return Some(format!("turn {} did not start: {error}", turn.body["id"]));
        }
    }
    None
}

/// The failure reason where a turn crashed with no command result (either the command did
/// not start or it exited without giving a result). One that exited can have said why.
fn turn_crashed(hub: &MemoryHub) -> Option<String> {
    not_started(hub).or_else(|| {
        let stored = hub.stored().into_iter();
        for turn in stored.filter(|s| s.subject == "evt.bridge.turn") {
            let Ok(turn) = turn.decode() else {
                continue;
            };
            if turn.body["phase"] == "failed" && turn.body["ending"] == json!({"kind": "crashed"}) {
                let id = &turn.body["id"];
                match turn.body.get("error").map(Value::as_str) {
                    None => return Some(format!("turn {id} crashed with no result")),
                    Some(Some(error)) if error.starts_with("roles turn failed") => {
                        return Some(format!("turn {id} crashed with no result: {error}"));
                    }
                    Some(_) => {}
                }
            }
        }
        None
    })
}

/// Fail with the reason where a turn's command did not start: what a test waits for
/// then does not come (hgl-ai#5183).
fn all_started(hub: &MemoryHub) {
    if let Some(why) = not_started(hub) {
        panic!("{why}");
    }
}

/// Prints, where its test fails, why turns failed and what the stand-ins for `roles`
/// and the adaptors wrote to stderr.
struct Reasons {
    hub: MemoryHub,
    dir: PathBuf,
}

impl Drop for Reasons {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let stored = self.hub.stored().into_iter();
        for turn in stored.filter(|s| s.subject == "evt.bridge.turn") {
            if let Ok(turn) = turn.decode()
                && turn.body["phase"] == "failed"
            {
                let (id, end) = (&turn.body["id"], &turn.body["ending"]);
                eprintln!("turn {id} failed: {end} {}", turn.body["error"]);
            }
        }
        for of in ["", "roles", "adaptor", "second/roles"] {
            let file = self.dir.join(of).join("stderr");
            if let Ok(said) = std::fs::read(file)
                && !said.is_empty()
            {
                eprintln!("stand-in {of}: {}", String::from_utf8_lossy(&said));
            }
        }
    }
}

struct H {
    /// First, so that it goes while the directory is there.
    _reasons: Reasons,
    _dir: tempfile::TempDir,
    /// The trees in use, held until the test ends.
    trees: Vec<std::sync::Arc<scope::Shared>>,
    p: Player,
    roles: CommandPlayer,
    /// The turns that the bridge tried to start, where [`no_command`] plays them.
    turns: std::sync::Arc<AtomicUsize>,
    opts: Options,
}

fn messages(hub: &MemoryHub, kind: &str) -> Vec<Message> {
    hub.stored()
        .into_iter()
        .filter(|s| s.subject == kind)
        .map(|s| s.decode().unwrap())
        .collect()
}

impl H {
    async fn new(holds: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // One identity for each service. The tests of the change to the hosts' cut over.
        let shared = scope::shared(&contracts(), false);
        let single = shared.path();
        let mut p = Player::new(std::slice::from_ref(&single)).unwrap();
        p.limit_reads(&unit());
        p.fixtures = Fixtures::new().doc("doc.rules.v2", "rules", rules(holds));
        let findings = p.supply_docs(&unit()).await;
        assert!(findings.is_empty(), "{findings:?}");
        let state = p.connect(&p.identity("state"));
        for issue in [11, 12, 13] {
            let key = format!("doc.state.thread.demo.{issue}");
            state.doc_create(&key, thread(issue)).await.unwrap();
        }
        let roles = CommandPlayer::new(
            &[contracts()],
            "cmd.roles.turn.v3",
            &dir.path().join("player"),
        )
        .unwrap();
        roles.answer(CLEAN).unwrap();
        #[cfg(not(feature = "integration"))]
        let program = roles.program().into();
        #[cfg(feature = "integration")]
        let program = stand_ins::preparing(dir.path(), roles.program());
        let mut opts = options(dir.path(), program);
        opts.tree = Some(single);
        let turns = Default::default();
        opts.played_command = no_command(&turns);
        let reasons = Reasons {
            hub: p.hub.clone(),
            dir: dir.path().into(),
        };
        Self {
            _reasons: reasons,
            _dir: dir,
            trees: vec![shared],
            p,
            roles,
            turns,
            opts,
        }
    }
    /// How many turns the bridge started, or tried to start where none can.
    fn ran(&self) -> usize {
        if cfg!(feature = "integration") {
            self.roles.runs().len()
        } else {
            self.turns.load(Ordering::Relaxed)
        }
    }
    async fn start(&self) -> Running {
        self.start_in(self.p.clock.now(), None).await
    }
    async fn start_in(&self, boot: kit::Time, boot_id: Option<&str>) -> Running {
        Bridge::start(
            self.p.connect(&self.p.identity("bridge")),
            self.opts.clone(),
            boot,
            boot_id.map(str::to_owned),
        )
        .await
        .unwrap()
    }
    async fn change(&self, rules: Value) {
        let hub = self.p.connect("rules");
        let doc = hub.doc_get(RULES).await.unwrap().unwrap();
        hub.doc_update(RULES, rules, doc.revision).await.unwrap();
    }
    /// A note that names no task, so its turn is the control seat's own.
    async fn send(&self, id: &str) -> Place {
        self.p
            .connect("coordinator")
            .send_note(
                "desk",
                Draft::new("note.assign", json!({"text":"private"})).id(id),
            )
            .await
            .unwrap()
            .place
    }
    /// A note about demo#12, which goes to that task's topic.
    async fn send_task(&self, id: &str) -> Place {
        self.p
            .connect("coordinator")
            .send_note(
                "desk",
                Draft::new("note.assign", json!({"text":"private"}))
                    .id(id)
                    .about(demo()),
            )
            .await
            .unwrap()
            .place
    }
    async fn until(&self, ready: impl Fn(&MemoryHub) -> bool) {
        self.p
            .hub
            .until(|hub| {
                all_started(hub);
                ready(hub)
            })
            .await;
    }
    /// Wait for `ready`, failing at once if a turn crashes without a result (either its
    /// command did not start or the stand-in exited before giving a result).
    async fn until_without_crash(&self, ready: impl Fn(&MemoryHub) -> bool) {
        self.p
            .hub
            .until(|hub| {
                if let Some(why) = turn_crashed(hub) {
                    panic!("{why}");
                }
                ready(hub)
            })
            .await;
    }
    /// Take the next delivery from `stream`, failing at once if a turn crashes without a
    /// result (such as when its command did not start).
    async fn next_delivery(&self, stream: &mut kit::Deliveries) -> kit::Delivery {
        use futures::StreamExt;
        tokio::select! {
            biased;
            next = stream.next() => next.unwrap().unwrap(),
            () = self.p.hub.until(|hub| turn_crashed(hub).is_some()) => {
                panic!("{}", turn_crashed(&self.p.hub).unwrap());
            }
        }
    }
    async fn ack(&self, place: &Place) {
        self.until(|h| h.events(place).contains(&Ev::Ack)).await;
    }
    async fn check_loop(&mut self, running: &mut Running) {
        let id = self
            .p
            .ask(
                "bridge",
                "run",
                json!({"turn":"gone","decision":{"action":"end"},"reason":"cancel"}),
            )
            .unwrap();
        running.wait(|s| s.answered.contains(&id)).await;
        assert_eq!(self.p.reply(&id).unwrap().body["state"], "done");
    }
    async fn state(&self, state: &str, queued: Option<u64>) {
        self.until(|h| {
            messages(h, "evt.bridge.seat").last().is_some_and(|m| {
                m.body["state"] == state && queued.is_none_or(|q| m.body["held"]["queued"] == q)
            })
        })
        .await;
    }
    async fn record(&self) -> Value {
        self.p
            .connect(&self.p.identity("bridge"))
            .doc_get(SEAT)
            .await
            .unwrap()
            .unwrap()
            .value
    }
    async fn doc(&self, name: &str) -> Value {
        let hub = self.p.connect(&self.p.identity("bridge"));
        hub.doc_get(name).await.unwrap().unwrap().value
    }
    fn events(&self, kind: &str) -> Vec<Message> {
        messages(&self.p.hub, kind)
    }
    fn check(&mut self) {
        let errors = self.p.check_published(&unit());
        assert!(errors.is_empty(), "{errors:#?}");
    }
}

crate::integration_items!("tests_contracts.rs");

fn restart() -> Value {
    let mut h = hold();
    h.as_object_mut().unwrap().remove("seats");
    h["restart"] = json!(true);
    h
}

/// The program ends with its seat loop, so that its service manager starts it
/// again: a service that only answers requests would hold the seats of nobody.
#[tokio::test(start_paused = true)]
async fn a_served_bridge_ends_with_an_error_when_its_seat_loop_stops() {
    let h = H::new(json!([])).await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serve = |stopped: tokio::sync::oneshot::Receiver<()>| {
        let hub = h.p.connect(&h.p.identity("bridge"));
        let stop = async { stopped.await.unwrap() };
        tokio::spawn(Bridge::serve(
            hub,
            h.opts.clone(),
            h.p.clock.now(),
            None,
            stop,
        ))
    };
    let served = serve(stopped);
    h.state("idle", None).await;
    let refresh = h.p.hub.gate(&format!("put:{SEAT}"));
    h.p.clock.advance(chrono::Duration::seconds(31));
    refresh.reached().await;
    h.p.clock.advance(chrono::Duration::seconds(61));
    let error = format!("{:#}", served.await.unwrap().unwrap_err());
    assert!(error.contains("seat loop stopped"), "{error}");
    assert!(error.contains("refresh overdue"), "{error}");
    drop(stop);

    // A stop is no error.
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let seen = h.events("evt.bridge.seat").len();
    let served = serve(stopped);
    h.p.hub
        .until(|hub| messages(hub, "evt.bridge.seat").len() > seen)
        .await;
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
}

/// A pass of the loop comes with any seat's work, and each statement costs every reader
/// of it (hgl-ai#7582). The `roles` program is not there, so each turn ends at once.
#[tokio::test(start_paused = true)]
async fn an_idle_control_seat_is_stated_once_while_another_works() {
    const PASSES: usize = 100;
    let mut h = H::new(json!([])).await;
    h.opts.roles = h.opts.data_dir.join("no-roles");
    h.opts.tuning.seat_alive_s = 60;
    let mut both = rules(json!([]));
    let mut other = both["seat"][0].clone();
    other["name"] = json!("other");
    both["seat"].as_array_mut().unwrap().push(other);
    h.change(both).await;
    let stated = |hub: &MemoryHub, name: &str| -> Vec<Value> {
        let seats = messages(hub, "evt.bridge.seat").into_iter();
        let own = seats.filter(|m| m.body["seat"]["name"] == name);
        own.map(|m| m.body).collect()
    };
    let desk = |hub: &MemoryHub| stated(hub, "desk");
    let idle = |hub: &MemoryHub| desk(hub).last().is_some_and(|b| b["state"] == "idle");
    let over = |hub: &MemoryHub| {
        let notes = messages(hub, "evt.bridge.note").into_iter();
        notes.filter(|m| m.body["state"] == "ended").count()
    };
    let mut running = h.start().await;
    // The logins are read: nothing more is to change for the desk.
    h.p.hub
        .until(|hub| idle(hub) && messages(hub, "evt.bridge.account").len() == 2)
        .await;
    h.check_loop(&mut running).await;
    // The start states each seat once.
    for name in ["desk", "other"] {
        let own = stated(&h.p.hub, name);
        assert_eq!(own.len(), 1, "{name}: {own:?}");
        assert_eq!(own[0]["state"], "idle");
    }
    let before = desk(&h.p.hub);
    let coordinator = h.p.connect("coordinator");
    for n in 0..PASSES {
        let note = Draft::new("note.assign", json!({"text":"work"})).id(format!("work-{n}"));
        coordinator.send_note("other", note).await.unwrap();
    }
    h.p.hub.until(|hub| over(hub) == PASSES).await;
    h.check_loop(&mut running).await;
    assert_eq!(desk(&h.p.hub), before);

    // The end of its own turn is news.
    h.send("own").await;
    let ended = |body: &Value| body["activity"]["last_turn_ended_at"].is_string();
    h.p.hub
        .until(|hub| idle(hub) && desk(hub).last().is_some_and(ended))
        .await;
    h.check_loop(&mut running).await;
    let after = desk(&h.p.hub);

    // With no change it is stated again after `seat_alive_s`, and not at each beat.
    let refreshes = |hub: &MemoryHub| hub.writes().iter().filter(|w| w.name == SEAT).count();
    let written = refreshes(&h.p.hub);
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.p.hub.until(|hub| refreshes(hub) > written).await;
    h.check_loop(&mut running).await;
    assert_eq!(desk(&h.p.hub), after);
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.p.hub.until(|hub| desk(hub).len() > after.len()).await;
    h.check_loop(&mut running).await;
    let again = desk(&h.p.hub);
    assert_eq!(again.len(), after.len() + 1);
    assert_eq!(again.last(), after.last());

    // A clock that is set back does not keep the repeat away.
    h.p.clock.advance(chrono::Duration::hours(-1));
    h.check_loop(&mut running).await;
    h.p.hub.until(|hub| desk(hub).len() > again.len()).await;
    h.check_loop(&mut running).await;
    let back = desk(&h.p.hub);
    assert_eq!(back.len(), again.len() + 1);
    assert_eq!(back.last(), after.last());
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn an_unfinished_drain_protects_the_boot_that_stops() {
    let mut h = H::new(json!([restart()])).await;
    h.p.connect(&h.p.identity("bridge")).doc_create(
        &format!("doc.bridge.drains.{PLAYED_HOST}"),
        json!({"7":{"id":"drain-seven","body":{"hold":7,"host":PLAYED_HOST,"boot":"20261217T010000Z"}}})
    ).await.unwrap();
    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    let drains = h.events("evt.bridge.drain");
    assert_eq!(drains.len(), 1);
    assert_eq!(drains[0].body["outcome"], "stopped");
    assert_eq!(
        drains[0].body["boot"],
        kit::clock::utc_stamp(h.p.clock.now())
    );
    assert_eq!(
        h.events("evt.bridge.seat").last().unwrap().body["state"],
        "stopped"
    );
    running.stop().await.unwrap();
    h.check();
}

/// The clock is set, the hold is cleared and a note waits. The bridge that comes back in
/// the same boot is still stopped.
#[tokio::test(start_paused = true)]
async fn a_stopped_answer_holds_in_its_boot_after_the_clock_was_set() {
    let mut h = H::new(json!([restart()])).await;
    let boot = h.p.clock.now();
    let running = h.start_in(boot, Some(BOOT_ID)).await;
    h.state("stopped", None).await;
    running.stop().await.unwrap();
    let drains = h.events("evt.bridge.drain");
    assert_eq!(drains.len(), 1);
    assert_eq!(drains[0].body["boot_id"], BOOT_ID);
    let up = h.events("evt.bridge.up").pop().unwrap();
    assert_eq!(up.body["boot_id"], BOOT_ID);
    h.change(rules(json!([]))).await;
    let place = h.send("later").await;
    let seen = h.events("evt.bridge.seat").len();
    let set = boot + chrono::Duration::hours(1);
    let mut running = h.start_in(set, Some(BOOT_ID)).await;
    h.p.hub
        .until(|hub| messages(hub, "evt.bridge.seat").len() > seen)
        .await;
    h.check_loop(&mut running).await;
    let seats = h.events("evt.bridge.seat");
    assert!(seats[seen..].iter().all(|m| m.body["state"] == "stopped"));
    assert!(h.p.hub.events(&place).is_empty());
    assert!(h.events("evt.bridge.turn").is_empty());
    assert_eq!(h.events("evt.bridge.drain").len(), 1);
    running.stop().await.unwrap();
    h.check();
}

/// The id tells the boot. Where the stored answer or the host has none, the time does.
#[tokio::test(start_paused = true)]
async fn a_stored_answer_is_matched_by_id_and_without_one_by_time() {
    let _tree = scope::shared(&contracts(), false);
    for (stored, own, same_time, state) in [
        (Some(BOOT_ID), Some(BOOT_ID), false, "stopped"),
        (Some("boot-before"), Some(BOOT_ID), true, "idle"),
        (None, Some(BOOT_ID), true, "stopped"),
        (None, Some(BOOT_ID), false, "idle"),
        (Some(BOOT_ID), None, true, "stopped"),
        (Some(BOOT_ID), None, false, "idle"),
    ] {
        let mut h = H::new(json!([])).await;
        let boot = match same_time {
            true => kit::clock::utc_stamp(h.p.clock.now()),
            false => "20250101T000000Z".into(),
        };
        let mut body = json!({"hold":7,"host":PLAYED_HOST,"boot":boot,"outcome":"stopped"});
        if let Some(id) = stored {
            body["boot_id"] = json!(id);
        }
        let row = json!({"7":{"id":"drain-seven","body":body,"published":true}});
        let key = format!("doc.bridge.drains.{PLAYED_HOST}");
        let bridge = h.p.connect(&h.p.identity("bridge"));
        bridge.doc_create(&key, row).await.unwrap();
        let running = h.start_in(h.p.clock.now(), own).await;
        h.state(state, None).await;
        running.stop().await.unwrap();
        h.check();
    }
}

/// A row that the boot before left undecided is answered for this boot, and does not keep
/// that boot's id.
#[tokio::test(start_paused = true)]
async fn an_answer_does_not_keep_the_id_of_the_boot_before() {
    let _tree = scope::shared(&contracts(), false);
    for own in [Some(BOOT_ID), None] {
        let mut h = H::new(json!([restart()])).await;
        let body = json!({"hold":7,"host":PLAYED_HOST,"boot":"20250101T000000Z",
            "boot_id":"boot-before"});
        let key = format!("doc.bridge.drains.{PLAYED_HOST}");
        let bridge = h.p.connect(&h.p.identity("bridge"));
        let row = json!({"7":{"id":"drain-seven","body":body}});
        bridge.doc_create(&key, row).await.unwrap();
        let running = h.start_in(h.p.clock.now(), own).await;
        h.state("stopped", None).await;
        running.stop().await.unwrap();
        let drains = h.events("evt.bridge.drain");
        assert_eq!(drains.len(), 1);
        let now = kit::clock::utc_stamp(h.p.clock.now());
        assert_eq!(drains[0].body["boot"], now);
        assert_eq!(drains[0].body["boot_id"], json!(own));
        h.check();
    }
}

/// The host's answer to a restart hold, as its bridge published it.
async fn answered(h: &H, id: &str, hold: u64, boot: &str) -> Place {
    let body = json!({"host":PLAYED_HOST,"hold":hold,"rules":1,"boot":boot,"outcome":"stopped"});
    let event = Draft::new("evt.bridge.drain", body).id(id).v(2);
    let bridge = h.p.connect(&h.p.identity("bridge"));
    bridge.publish(event).await.unwrap().place
}

/// Nothing was published, so nobody was told: the hold is answered as on a first start.
#[tokio::test(start_paused = true)]
async fn a_drain_record_that_cannot_be_read_is_kept_and_written_again() {
    let mut h = H::new(json!([restart()])).await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let key = format!("doc.bridge.drains.{PLAYED_HOST}");
    let bad = json!({"7":"stopped"});
    let at = bridge.doc_create(&key, bad.clone()).await.unwrap();
    let mut running = h.start().await;
    let kept = format!("doc.bridge.drains-kept.{PLAYED_HOST}.{at}");
    assert_eq!(h.doc(&kept).await, bad);
    h.check_loop(&mut running).await;
    assert_eq!(h.doc(&key).await["7"]["published"], true);
    let drains = h.events("evt.bridge.drain");
    assert_eq!(drains.len(), 1);
    assert_eq!(drains[0].body["hold"], 7);
    let hub = h.p.connect("operator");
    let until = h.p.clock.now() + chrono::Duration::minutes(5);
    let ask = Draft::new("req.bridge.health", json!({}));
    let kit::Answer::Reply(health) = hub.request(ask, until).await.unwrap() else {
        panic!("no answer")
    };
    let checks = health.body["value"]["checks"].as_array().unwrap();
    let check = checks.iter().find(|c| c["name"] == "drains").unwrap();
    assert_eq!(check["level"], "warn");
    let detail = check["detail"].as_str().unwrap();
    assert!(detail.contains("doc.bridge.drains-kept."), "{detail}");
    running.stop().await.unwrap();
    h.check();
}

/// A stopped answer of this boot is on the hub alone. It is found there, is not stated
/// again, and no turn starts. An inactive answer of the boot before
/// stops nothing and leaves a receipt before it leaves the outbox.
#[tokio::test(start_paused = true)]
async fn a_rebuilt_drain_record_has_the_answers_that_were_published() {
    let _tree = scope::shared(&contracts(), false);
    // Each has a row that JSON reads: an answer with no boot, and one still to give
    // that names no host.
    let bad = [
        json!({"7":{"id":"drain-seven","published":true,
            "body":{"hold":7,"host":PLAYED_HOST,"outcome":"stopped"}}}),
        json!({"9":{"id":"drain-nine","body":{"hold":9,"boot":"20250101T000000Z"}}}),
    ];
    for ((of_this_boot, state), bad) in [(true, "stopped"), (false, "idle")].into_iter().zip(bad) {
        let mut h = H::new(json!([])).await;
        let boot = match of_this_boot {
            true => kit::clock::utc_stamp(h.p.clock.now()),
            false => "20250101T000000Z".into(),
        };
        answered(&h, "drain-seven", 7, &boot).await;
        let key = format!("doc.bridge.drains.{PLAYED_HOST}");
        let bridge = h.p.connect(&h.p.identity("bridge"));
        let damaged = bridge.doc_create(&key, bad).await.unwrap();
        let running = h.start().await;
        h.state(state, None).await;
        let writes = h.p.hub.writes();
        let rebuilt = writes
            .iter()
            .find(|w| w.name == key && w.revision > damaged)
            .expect("the damaged outbox was rebuilt");
        assert!(rebuilt.value.get("9").is_none());
        let record = bridge.doc_get(&key).await.unwrap().unwrap();
        let receipt = format!("doc.bridge.drain-receipt.{PLAYED_HOST}.7");
        if of_this_boot {
            assert_eq!(rebuilt.value["7"]["id"], "drain-seven");
            assert_eq!(rebuilt.value["7"]["published"], true);
            assert_eq!(record.value, rebuilt.value);
            assert!(bridge.doc_get(&receipt).await.unwrap().is_none());
        } else {
            let mark = bridge.doc_get(&receipt).await.unwrap().unwrap();
            assert_eq!(mark.value, 7);
            assert!(damaged < mark.revision && mark.revision < rebuilt.revision);
            assert_eq!(rebuilt.value, json!({}));
            assert_eq!(record.value, json!({}));
        }
        assert_eq!(h.events("evt.bridge.drain").len(), 1);
        running.stop().await.unwrap();
        h.check();
    }
}

/// What the hub lost since the boot can be a stopped answer. The bridge starts no turn in
/// this boot, also after a restart of its own, which reads the new record.
#[tokio::test(start_paused = true)]
async fn a_gap_in_the_events_since_the_boot_counts_as_a_stopped_answer() {
    let mut h = H::new(json!([])).await;
    let boot = kit::clock::utc_stamp(h.p.clock.now());
    let lost = answered(&h, "drain-seven", 7, &boot).await;
    answered(&h, "drain-eight", 8, "20250101T000000Z").await;
    h.p.hub.remove(&lost);
    let key = format!("doc.bridge.drains.{PLAYED_HOST}");
    let bridge = h.p.connect(&h.p.identity("bridge"));
    bridge.doc_create(&key, json!("broken")).await.unwrap();
    bridge
        .doc_create(
            &format!("doc.bridge.drain-receipt.{PLAYED_HOST}.8"),
            json!(8),
        )
        .await
        .unwrap();
    // The clock is set between the two starts.
    for set in [0, 1] {
        let seen = h.events("evt.bridge.seat").len();
        let boot = h.p.clock.now() + chrono::Duration::hours(set);
        let running = h.start_in(boot, Some(BOOT_ID)).await;
        h.p.hub
            .until(|hub| messages(hub, "evt.bridge.seat").len() > seen)
            .await;
        let last = h.events("evt.bridge.seat").pop().unwrap();
        assert_eq!(last.body["state"], "stopped");
        running.stop().await.unwrap();
        assert!(h.doc(&key).await.get("8").is_none());
        assert_eq!(
            h.doc(&format!("doc.bridge.drain-receipt.{PLAYED_HOST}.8"))
                .await,
            8
        );
    }
    h.check();
}

#[tokio::test(start_paused = true)]
async fn rebuild_preserves_a_prior_answer_until_the_holds_are_known() {
    let mut h = H::new(json!([])).await;
    h.change(rules(json!([restart(), "broken"]))).await;
    answered(&h, "drain-seven", 7, "20250101T000000Z").await;
    let key = format!("doc.bridge.drains.{PLAYED_HOST}");
    let bridge = h.p.connect(&h.p.identity("bridge"));
    bridge.doc_create(&key, json!("broken")).await.unwrap();
    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    assert_eq!(h.doc(&key).await["7"]["id"], "drain-seven");
    h.change(rules(json!([restart()]))).await;
    h.check_loop(&mut running).await;
    assert_eq!(h.doc(&key).await["7"]["id"], "drain-seven");
    assert_eq!(h.events("evt.bridge.drain").len(), 1);
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_decided_drain_replays_under_invalid_rules_and_the_first_beat_is_stopped() {
    let mut h = H::new(json!([])).await;
    h.change(rules(json!("broken"))).await;
    h.p.connect(&h.p.identity("bridge"))
        .doc_create(
            &format!("doc.bridge.drains.{PLAYED_HOST}"),
            json!({"7":{"id":"drain-seven","body":{"hold":7,"host":PLAYED_HOST,
            "boot":kit::clock::utc_stamp(h.p.clock.now()),"outcome":"stopped"}}}),
        )
        .await
        .unwrap();
    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    assert_eq!(h.events("evt.bridge.drain").len(), 1);
    h.change(rules(json!([restart()]))).await;
    h.check_loop(&mut running).await;
    assert_eq!(h.events("evt.bridge.seat")[0].body["state"], "stopped");
    assert_eq!(h.events("evt.bridge.drain").len(), 1);
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_lost_note_comparison_takes_the_seat_write_back() {
    let mut h = H::new(json!([])).await;
    let running = h.start().await;
    h.state("idle", None).await;
    let gate = h.p.hub.gate(&format!("wrote:{SEAT}"));
    let place = h.send("race").await;
    gate.reached().await;
    assert_eq!(h.record().await["turn"]["notes"], json!(["race"]));
    h.p.connect(&h.p.identity("bridge")).doc_create("doc.bridge.note.race",
        json!({"seat":{"kind":"control","name":"desk"},"note":"race","end":{"kind":"drop","request":"drop-it"}})).await.unwrap();
    gate.open();
    h.ack(&place).await;
    assert!(h.record().await.get("turn").is_none());
    assert_eq!(h.ran(), 0);
    running.stop().await.unwrap();
    h.check();
}

/// `all_started` checks the decoded failed phase, crashed ending and error prefix,
/// so a summary or unrelated failure quoting the phrase does not trip it.
#[tokio::test(start_paused = true)]
async fn all_started_ignores_a_quoted_phrase_and_other_endings() {
    let h = H::new(json!([])).await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let seat = json!({"kind":"control","name":"desk"});
    let base = |phase: &str, outcome: &str| {
        json!({"phase":phase,"id":"20261219T120000Z-host-a-desk-1","host":PLAYED_HOST,
            "seat":seat,"started_at":"20261219T120000Z","ended_at":"20261219T120000Z",
            "duration_ms":0,"notes":[{"id":"one"}],"family":"gpt","can_write":false,
            "outcome":outcome})
    };
    let mut clean = base("ended", "clean");
    clean["summary"] = json!(format!("explained `{NOT_STARTED}` in docs"));
    bridge
        .publish(Draft::new("evt.bridge.turn", clean).v(3).id("t-clean"))
        .await
        .unwrap();
    let mut refused = base("failed", "failed");
    refused["ending"] = json!({"kind":"refused","why":NOT_STARTED});
    refused["error"] = json!(NOT_STARTED);
    bridge
        .publish(Draft::new("evt.bridge.turn", refused).v(3).id("t-refused"))
        .await
        .unwrap();
    let mut unrelated = base("failed", "failed");
    unrelated["ending"] = json!({"kind":"crashed"});
    unrelated["error"] = json!(format!("unrelated: {NOT_STARTED}"));
    bridge
        .publish(Draft::new("evt.bridge.turn", unrelated).v(3).id("t-other"))
        .await
        .unwrap();
    all_started(&h.p.hub);
    let mut crashed = base("failed", "failed");
    crashed["ending"] = json!({"kind":"crashed"});
    crashed["error"] = json!(format!("{NOT_STARTED} (spawn): permission denied"));
    bridge
        .publish(Draft::new("evt.bridge.turn", crashed).v(3).id("t-spawn"))
        .await
        .unwrap();
    assert!(not_started(&h.p.hub).is_some());
}

#[tokio::test(start_paused = true)]
async fn an_ending_note_waits_and_keeps_its_place() {
    let mut h = H::new(json!([hold()])).await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    bridge
        .doc_create(
            SEAT,
            json!({"seat":{"kind":"control","name":"desk"},
        "asks":[{"id":"old","kind":"test","task":{"repo":"demo","issue":12}}]}),
        )
        .await
        .unwrap();
    let running = h.start().await;
    let place = h.send_task("queued").await;
    let end =
        h.p.connect("coordinator")
            .send_note(
                "desk",
                Draft::new("note.closed", json!({}))
                    .id("closed")
                    .about(kit::About {
                        repo: Some("demo".into()),
                        issue: Some(12),
                        ..Default::default()
                    }),
            )
            .await
            .unwrap()
            .place;
    h.state("held", Some(2)).await;
    h.change(rules(json!([]))).await;
    h.ack(&end).await;
    h.ack(&place).await;
    // The closure ends the topic with no turn, so both notes are dropped.
    assert_eq!(h.ran(), 0);
    for note in ["closed", "queued"] {
        let end = &h.doc(&format!("doc.bridge.note.{note}")).await["end"];
        assert_eq!(end["kind"], "drop");
        assert!(end["cleared"]["revision"].as_u64().unwrap() > 0);
    }
    assert_eq!(h.record().await["asks"], json!([]));
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn the_first_control_inbox_settles_a_drop_by_the_destination_alone() {
    let mut h = H::new(json!([])).await;
    let hub = h.p.connect(&h.p.identity("bridge"));
    let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
    let place = h.send_task("moved").await;
    let key = "doc.bridge.note.moved";
    let revision = hub
        .doc_create(
            key,
            json!({"note":"moved","seat":worker,
        "seq":place.seq,"end":{"kind":"drop","cleared":{"revision":7},"at":"20261218T000000Z"}}),
        )
        .await
        .unwrap();
    let drop = json!({"note":"moved","seat":worker,"state":"ended","end":"drop",
        "reason":"cleared","sender":"coordinator","kind":"note.assign",
        "task":{"repo":"demo","issue":12}});
    hub.publish(Draft::new("evt.bridge.note", drop.clone()).id("already-dropped"))
        .await
        .unwrap();
    let running = h.start().await;
    h.ack(&place).await;
    let notices = h.events("evt.bridge.note");
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].body, drop);
    assert_eq!(hub.doc_get(key).await.unwrap().unwrap().revision, revision);
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_rules_reply_ready_during_renewal_admits_the_waiting_note() {
    let mut h = H::new(json!([])).await;
    h.opts.roles = h.opts.data_dir.join("no-roles");
    let running = h.start().await;
    let hub = &h.p.hub;
    hub.until(|hub| messages(hub, "evt.bridge.account").len() == 2)
        .await;
    let note = hub.gate("get:doc.bridge.note.slow-rules");
    h.send("slow-rules").await;
    note.reached().await;
    let rules = hub.gate(&format!("get:{RULES}"));
    h.p.clock.advance(chrono::Duration::seconds(20));
    note.open();
    rules.reached().await;
    let renewal = hub.gate(&format!("put:{SEAT}"));
    h.p.clock.advance(chrono::Duration::seconds(10));
    renewal.reached().await;
    h.p.clock.advance(chrono::Duration::seconds(5));
    rules.open();
    let basis = hub.gate(&format!("get:{RULES}"));
    h.p.clock.advance(chrono::Duration::seconds(15));
    renewal.open();
    // The next read must check the written turn, not restart admission.
    basis.reached().await;
    assert!(h.record().await["turn"]["id"].is_string());
    basis.open();
    hub.until(|hub| {
        messages(hub, "evt.bridge.note")
            .iter()
            .any(|m| m.body["state"] == "ended")
    })
    .await;
    running.stop().await.unwrap();
    h.check();
}

async fn start_controls(h: &H, count: usize) -> Running {
    let mut config = rules(json!([]));
    for i in 1..count {
        let mut row = config["seat"][0].clone();
        row["name"] = json!(format!("desk-{i}"));
        config["seat"].as_array_mut().unwrap().push(row);
    }
    h.change(config).await;
    let running = h.start().await;
    h.p.hub
        .until(|hub| messages(hub, "evt.bridge.seat").len() >= count)
        .await;
    running
}

#[tokio::test(start_paused = true)]
async fn full_beat_writes_still_let_the_loop_read_rules() {
    let _tree = scope::shared(&contracts(), false);
    let mut h = H::new(json!([])).await;
    let running = start_controls(&h, 1).await;
    let hub = &h.p.hub;
    let writes: Vec<_> = (0..4).map(|_| hub.gate(&format!("put:{SEAT}"))).collect();
    // A keeper can write concurrently with the first rules read.
    let read = hub.gate(&format!("get:{RULES}"));
    h.p.clock.advance(chrono::Duration::seconds(30));
    writes[0].reached().await;
    let next = hub.gate(&format!("put:{SEAT}"));
    for gate in writes {
        gate.reached().await;
        h.p.clock.advance(chrono::Duration::seconds(30));
        gate.open();
    }
    tokio::select! {
        biased;
        ()=read.reached()=>{},
        ()=next.reached()=>panic!("reconciliation lost its whole allowance"),
    }
    read.open();
    next.open();
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn the_next_renewal_runs_while_the_rules_read_is_still_pending() {
    let _tree = scope::shared(&contracts(), false);
    let mut h = H::new(json!([])).await;
    let running = start_controls(&h, 4).await;
    let hub = &h.p.hub;
    let keys = std::iter::once(SEAT.to_owned())
        .chain((1..4).map(|i| format!("{SEAT}-{i}")))
        .collect::<Vec<_>>();
    let gates = || {
        keys.iter()
            .map(|key| hub.gate(&format!("put:{key}")))
            .collect::<Vec<_>>()
    };
    let first = gates();
    // A keeper can write concurrently with the first rules read.
    let read = hub.gate(&format!("get:{RULES}"));
    h.p.clock.advance(chrono::Duration::seconds(30));
    for gate in &first {
        gate.reached().await;
    }
    let second = gates();
    h.p.clock.advance(chrono::Duration::seconds(8));
    for gate in first {
        gate.open();
    }
    read.reached().await;
    h.p.clock.advance(chrono::Duration::seconds(22));
    for gate in &second {
        gate.reached().await;
    }
    h.p.clock.advance(chrono::Duration::seconds(8));
    for gate in second {
        gate.open();
    }
    read.open();
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn hanging_refreshes_stop_every_seat_before_its_lease_can_expire() {
    let _tree = scope::shared(&contracts(), false);
    for count in [1, 3, 20] {
        let mut h = H::new(json!([])).await;
        let running = start_controls(&h, count).await;
        let gate = h.p.hub.gate(&format!("put:{SEAT}"));
        h.p.clock.advance(chrono::Duration::seconds(30));
        gate.reached().await;
        h.p.clock.advance(chrono::Duration::seconds(60));
        let ended = running.join().await.unwrap_err();
        assert!(ended.to_string().contains("overdue"), "{ended}");
        assert_eq!(h.ran(), 0);
        h.check();
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_seat_lease_stops_the_seat() {
    let mut h = H::new(json!([])).await;
    let running = h.start().await;
    h.state("idle", None).await;
    let old = h.p.connect("bridge.other");
    let gate = h.p.hub.gate(&format!("put:{SEAT}"));
    let place = h.send("taken-over").await;
    gate.reached().await;
    let doc = old.doc_get(SEAT).await.unwrap().unwrap();
    let mut value = doc.value;
    value["serving"] = json!("other");
    old.doc_update(SEAT, value, doc.revision).await.unwrap();
    gate.open();
    let ended = running.join().await.unwrap_err();
    assert!(matches!(ended, kit::HubError::Conflict { .. }), "{ended}");
    assert!(h.p.hub.events(&place).is_empty());
    assert_eq!(h.record().await["serving"], "other");
    assert_eq!(h.ran(), 0);
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_clear_after_the_first_held_beat_still_gets_one_answer() {
    let mut h = H::new(json!([])).await;
    let key = format!("doc.bridge.drains.{PLAYED_HOST}");
    h.p.connect(&h.p.identity("bridge"))
        .doc_create(&key, json!({}))
        .await
        .unwrap();
    let running = h.start().await;
    h.state("idle", None).await;
    let first = h.p.hub.gate(&format!("wrote:{key}"));
    h.change(rules(json!([restart()]))).await;
    first.reached().await;
    assert_eq!(
        h.events("evt.bridge.seat").last().unwrap().body["state"],
        "idle"
    );
    let decision = h.p.hub.gate(&format!("put:{key}"));
    first.open();
    decision.reached().await;
    assert_eq!(
        h.events("evt.bridge.seat").last().unwrap().body["state"],
        "held"
    );
    running.stop().await.unwrap();
    h.change(rules(json!([]))).await;
    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    let events = h.events("evt.bridge.drain");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body["outcome"], "not-stopped");
    running.stop().await.unwrap();
    h.check();
}

fn cancel(ask: &str, seat: &str) -> Value {
    json!({"wait":{"seat":{"kind":"control","name":seat},"task":{"repo":"demo","issue":12},"ask":ask},
        "decision":{"action":"end"},"reason":"cancel"})
}

#[tokio::test(start_paused = true)]
async fn a_wait_cancellation_replays_its_durable_reply_after_a_cut() {
    let mut h = H::new(json!([])).await;
    h.p.connect(&h.p.identity("bridge"))
        .doc_create(
            SEAT,
            json!({"seat":{"kind":"control","name":"desk"},
        "asks":[{"kind":"build","id":"old","task":{"repo":"demo","issue":12}}]}),
        )
        .await
        .unwrap();
    let running = h.start().await;
    h.state("waiting", None).await;
    let gate = h.p.hub.gate(&format!("wrote:{SEAT}"));
    let id = h.p.ask("bridge", "run", cancel("old", "desk")).unwrap();
    gate.reached().await;
    assert_eq!(h.record().await["asks"], json!([]));
    assert!(h.p.reply(&id).is_none());
    assert!(running.stop_unless(std::future::ready(())).await.is_none());
    let mut running = h.start().await;
    running.wait(|s| s.answered.contains(&id)).await;
    let answer = h.p.reply(&id).unwrap();
    assert_eq!(answer.body["state"], "done");
    assert_eq!(answer.body["repeated"], true);
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_mixed_go_on_and_wait_never_cancels_an_ask() {
    let mut h = H::new(json!([])).await;
    h.p.connect(&h.p.identity("bridge"))
        .doc_create(
            SEAT,
            json!({"seat":{"kind":"control","name":"desk"},
        "asks":[{"kind":"build","id":"old","task":{"repo":"demo","issue":12}}]}),
        )
        .await
        .unwrap();
    let mut running = h.start().await;
    h.state("waiting", None).await;
    let mut mixed = cancel("old", "desk");
    mixed["turn"] = json!("another");
    mixed["warning"] = json!("soft-limit-1");
    mixed["decision"] = json!({"action":"go-on","after_secs":60});
    assert!(
        h.p.contracts
            .check_value("req.bridge.run.v1", &mixed)
            .is_empty()
    );
    let id = h.p.ask("bridge", "run", mixed).unwrap();
    running.wait(|s| s.answered.contains(&id)).await;
    assert_eq!(h.p.reply(&id).unwrap().body["state"], "refused");
    assert_eq!(h.record().await["asks"][0]["id"], "old");
    running.stop().await.unwrap();
    h.check();
}

// Give the command player a real turn example with one checked message.
#[cfg(feature = "integration")]
fn event_turn(h: &mut H, message: Value) {
    turn_result(h, "messages", json!([message]));
}

/// Play a real turn example whose result has `value` as its `field`. The player given
/// has the runs; `h.roles` stays as it was.
#[cfg(feature = "integration")]
fn turn_result(h: &mut H, field: &str, value: Value) -> CommandPlayer {
    let id = "cmd.roles.turn.v3";
    let root = h._dir.path().join("event");
    let ok = root.join(format!("{id}.examples/ok"));
    std::fs::create_dir_all(&ok).unwrap();
    let schema = h.p.contracts.schema(id).unwrap();
    std::fs::copy(schema, root.join(schema.file_name().unwrap())).unwrap();
    let mut turn =
        h.p.contracts
            .examples(id)
            .unwrap()
            .0
            .into_iter()
            .find(|e| e.file.ends_with(CLEAN))
            .unwrap()
            .value;
    turn["result"][field] = value;
    std::fs::write(ok.join(CLEAN), turn.to_string()).unwrap();
    let player = CommandPlayer::new(&[root], id, &h._dir.path().join("event-player")).unwrap();
    player.answer(CLEAN).unwrap();
    h.opts.roles = player.program().into();
    player
}

#[tokio::test(start_paused = true)]
async fn removing_a_helped_claim_recovers_its_pending_event() {
    retire_a_helped_claim(false).await;
}

#[tokio::test(start_paused = true)]
async fn restarting_with_a_sealed_claim_recovers_its_pending_event_before_drain() {
    retire_a_helped_claim(true).await;
}

async fn retire_a_helped_claim(restart_successor: bool) {
    let mut h = H::new(json!([])).await;
    h.change(json!({})).await;
    let mut opts = on(&h.opts, "second");
    opts.data_dir.push("second");
    let start_second = || {
        Bridge::start(
            h.p.connect("bridge.second"),
            opts.clone(),
            h.p.clock.now(),
            None,
        )
    };
    let mut second = start_second().await.unwrap();

    // The successor has already scanned the seat keys at startup.
    let sender = h.p.identity("bridge");
    let id = "pending";
    let task = json!({"repo":"demo","issue":12});
    let ask = json!({"kind":"debug","id":id,"task":task,"event_id":id});
    let event = json!({"kind":"evt.roles.asked","v":1,"id":id,"role":"designer","sender":sender,
        "turn":"20261219T120000Z-first-desk-1","about":{"repo":"demo","issue":12,"ask":id},
        "body":{"ask":"debug","run":"20261218-170500-9c2e41","text":"Investigate"}});
    h.p.connect(&sender)
        .doc_create(
            SEAT,
            json!({"seat":{"kind":"control","name":"desk"},
                "serving":PLAYED_HOST,"asks":[ask],"events":[event]}),
        )
        .await
        .unwrap();
    let proposal = h.p.hub.gate("put:doc.bridge.recovery.desk");
    let first = h.start().await;
    proposal.reached().await;

    let claim = h.p.hub.gate(&format!("put:{SEAT}"));
    let mut config = rules(json!([]));
    config["accounts"]["login"]["host"] = json!("second");
    h.change(config).await;
    claim.reached().await;

    let mut hold = restart();
    hold["host"] = json!("second");
    let removed = json!({"dispatch_hold":{"holds":[hold]}});
    let stopped = |hub: &MemoryHub| {
        messages(hub, "evt.bridge.drain")
            .iter()
            .any(|m| m.body["host"] == "second" && m.body["outcome"] == "stopped")
    };
    let claim = if restart_successor {
        // Stop after the journal fence commits, before the seat CAS. On
        // restart B sees the hold and has no assignment to take.
        second.stop().await.unwrap();
        h.change(removed).await;
        let recovery = h.p.hub.gate(&format!("put:{SEAT}"));
        second = start_second().await.unwrap();
        tokio::select! {
            () = recovery.reached() => {}
            () = h.p.hub.until(stopped) => recovery.open(),
        }
        recovery
    } else {
        h.change(removed).await;
        claim
    };
    proposal.open();
    // B still has not written the seat. A completes the sealed claim on
    // B's behalf when its proposal loses to the journal fence.
    h.p.hub
        .until(|hub| {
            hub.writes()
                .iter()
                .any(|w| w.name == SEAT && w.value["serving"] == "second")
        })
        .await;
    assert!(h.events("evt.roles.asked").is_empty());
    assert!(!stopped(&h.p.hub), "drain stopped before replay");

    claim.open();
    if restart_successor {
        // The drain record now precedes the first seat read. Wait for
        // B's loop to answer its own mailbox so the retry beat is armed
        // before advancing scripted time. A can take shared requests too.
        let slot = "doc.bridge.run.second";
        let (mut env, body) = Draft::new("req.bridge.run", cancel("absent", "missing"))
            .id("check-loop")
            .stamp("operator", &h.p.clock);
        env.until = Some(h.p.clock.now() + chrono::Duration::minutes(1));
        h.p.connect(&sender)
            .doc_create(
                slot,
                json!({"attempt":"check-loop","request":{"env":env,"body":body}}),
            )
            .await
            .unwrap();
        h.p.hub
            .until(|hub| {
                hub.writes()
                    .iter()
                    .any(|w| w.name == slot && w.value.get("reply").is_some())
            })
            .await;
        h.p.clock.advance(chrono::Duration::seconds(30));
    }
    h.p.hub.until(stopped).await;

    let released = h.record().await;
    assert!(released.get("serving").is_none());
    assert!(released.get("events").is_none());
    assert_eq!(released["asks"], json!([ask]));
    let events = h.events("evt.roles.asked");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].env.id, id);
    assert_eq!(events[0].env.sender, sender);
    second.stop().await.unwrap();
    first.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_configured_takeover_rebuilds_a_missing_start_with_its_binding() {
    let mut h = H::new(json!([])).await;
    let first = h.p.connect("bridge.first");
    let seat = json!({"kind":"control","name":"desk"});
    let id = "20261219T120000Z-first-desk-1";
    first
        .doc_create(
            SEAT,
            json!({"seat":seat,"serving":"first",
        "turn":{"id":id,"started_at":"20261219T120000Z","notes":["missing"],"end_id":"end"}}),
        )
        .await
        .unwrap();
    first
        .doc_create(
            "doc.bridge.note.missing",
            json!({"note":"missing","seat":seat,"end":{"kind":"turn","turn":id}}),
        )
        .await
        .unwrap();
    h.p.clock.advance(chrono::Duration::minutes(2));
    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    let turns = h.events("evt.bridge.turn");
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].body["host"], PLAYED_HOST);
    assert_eq!(turns[0].body["family"], "gpt");
    assert_eq!(turns[0].body["role"], "designer");
    assert_eq!(turns[1].body["ending"]["kind"], "restart");
    running.stop().await.unwrap();
    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    let notices = h.events("evt.bridge.note");
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].body,
        json!({"seat":seat,"note":"missing","turn":id,
        "state":"ended","end":"turn"})
    );
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_helped_claim_retires_a_turn_without_a_saved_start() {
    retire_without_saved_start(true).await;
}

#[tokio::test(start_paused = true)]
async fn a_sealed_claim_drains_a_turn_without_a_saved_start() {
    retire_without_saved_start(false).await;
}

async fn retire_without_saved_start(helped: bool) {
    let mut h = H::new(json!([])).await;
    h.change(json!({})).await;
    // Create the seat after the startup scan, before the first rules reload.
    let scan = h.p.hub.gate(&format!("get:{RULES}"));
    let mut running = h.start().await;
    scan.reached().await;
    let first = h.p.connect("bridge.first");
    let seat = json!({"kind":"control","name":"desk"});
    let task = json!({"repo":"demo","issue":12});
    let at = "20261219T120000Z";
    let id = format!("{at}-{}", "a".repeat(if helped { 138 } else { 143 }));
    let turn = json!({"id":id,"started_at":at,"notes":["admitted"],"end_id":"end"});
    let ask = json!({"kind":"debug","id":"pending","task":task,"event_id":"pending"});
    let event = json!({"kind":"evt.roles.asked","v":1,"id":"pending","role":"designer",
        "sender":"bridge.first","turn":id,"about":{"repo":"demo","issue":12,"ask":"pending"},
        "body":{"ask":"debug","run":"20261218-170500-9c2e41","text":"Investigate"}});
    let mut value =
        json!({"seat":seat,"serving":"first","turn":turn,"asks":[ask],"events":[event]});
    let revision = first.doc_create(SEAT, value.clone()).await.unwrap();
    h.send_task("admitted").await;
    first
        .doc_create(
            "doc.bridge.note.admitted",
            json!({"note":"admitted","seat":seat,"end":{"kind":"turn","turn":id}}),
        )
        .await
        .unwrap();
    if helped {
        // The original bridge already published the start under its own binding.
        let start = json!({"id":id,"started_at":at,"seat":seat,"task":task,"phase":"started",
            "notes":[{"id":"admitted"}],"can_write":false,"host":"first","family":"claude"});
        first
            .publish(Draft::new("evt.bridge.turn", start).v(2).id(&id))
            .await
            .unwrap();
    }
    h.p.clock.advance(chrono::Duration::minutes(2));
    scan.open();
    let claim = h.p.hub.gate(&format!("put:{SEAT}"));
    h.change(rules(json!([]))).await;
    claim.reached().await;
    let removed = json!({"dispatch_hold":{"holds":[restart()]}});
    if helped {
        // A helper wins the seat CAS for the sealed host. The conflict must
        // leave the seat queued for recovery when the assignment disappears.
        value["serving"] = json!(PLAYED_HOST);
        first.doc_update(SEAT, value, revision).await.unwrap();
        claim.open();
        h.check_loop(&mut running).await;
        h.change(removed).await;
    } else {
        running.stop().await.unwrap();
        h.change(removed).await;
        running = h.start().await;
    }
    h.check_loop(&mut running).await;
    assert!(h.events("evt.bridge.drain").is_empty());
    let mut opts = on(&h.opts, "first");
    opts.data_dir.push("first");
    let sender = Bridge::start(first.clone(), opts, h.p.clock.now(), None)
        .await
        .unwrap();
    h.p.hub
        .until(|hub| !messages(hub, "evt.bridge.drain").is_empty())
        .await;
    assert_eq!(h.events("evt.bridge.drain")[0].body["outcome"], "stopped");
    let released = first.doc_get(SEAT).await.unwrap().unwrap();
    assert!(released.value.get("serving").is_none());
    assert!(released.value.get("turn").is_none());
    assert!(released.value.get("events").is_none());
    assert_eq!(released.value["asks"], json!([ask]));
    assert_eq!(released.value["turns"][0]["published"], true);
    sender.stop().await.unwrap();
    running.stop().await.unwrap();

    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    assert_eq!(
        first.doc_get(SEAT).await.unwrap().unwrap().revision,
        released.revision
    );
    assert_eq!(h.events("evt.roles.asked").len(), 1);
    assert_eq!(h.events("evt.bridge.drain").len(), 1);
    let notices = h.events("evt.bridge.note");
    assert_eq!(notices.len(), 1);
    let expected = if helped {
        format!("note-{id}")
    } else {
        use sha2::{Digest, Sha256};
        format!("note-{:x}", Sha256::digest(&id))
    };
    assert_eq!(notices[0].env.id, expected);
    assert_eq!(notices[0].body["task"], task);
    assert_eq!(notices[0].body["turn"], id);
    let turns = h.events("evt.bridge.turn");
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].env.id, id);
    assert_eq!(turns[0].body["task"], task);
    assert_eq!(
        turns[0].body["host"],
        if helped { "first" } else { PLAYED_HOST }
    );
    assert_eq!(turns[0].body["can_write"], false);
    assert_eq!(turns[0].body["notes"][0]["id"], "admitted");
    assert_eq!(turns[1].env.id, "end");
    assert_eq!(turns[1].body["ending"]["kind"], "restart");
    assert_eq!(
        turns[1].body["family"],
        if helped { json!("claude") } else { Value::Null }
    );
    assert_eq!(turns[1].body["task"], task);
    assert_eq!(h.ran(), 0);
    running.stop().await.unwrap();
    h.check();
}

// An admitted turn without either snapshot. Its task is available only
// from the note or the previous holder's published events.
async fn inherited_turn(retiring: bool, expired: bool) -> (H, Value) {
    let h = H::new(json!([])).await;
    if retiring {
        h.change(json!({})).await;
    }
    let first = h.p.connect("bridge.first");
    let seat = json!({"kind":"control","name":"desk"});
    let id = "20261219T120000Z-first-desk-1";
    let turn = json!({"id":id,"started_at":"20261219T120000Z","notes":["admitted"],"end_id":"end"});
    first
        .doc_create(SEAT, json!({"seat":seat,"serving":PLAYED_HOST,"turn":turn}))
        .await
        .unwrap();
    first
        .doc_create(
            "doc.bridge.note.admitted",
            json!({"note":"admitted","seat":seat,"end":{"kind":"turn","turn":id}}),
        )
        .await
        .unwrap();
    let mut note = json!({"id":"admitted","kind":"assign","from":"coordinator"});
    if !expired {
        note["seq"] = json!(h.send_task("admitted").await.seq);
    }
    let start = json!({"id":id,"started_at":turn["started_at"],"seat":seat,
        "task":{"repo":"demo","issue":12},"phase":"started","notes":[note],
        "can_write":false,"host":"first","family":"claude"});
    (h, start)
}

#[tokio::test(start_paused = true)]
async fn a_racing_start_supplies_the_winning_binding_on_takeover_and_retirement() {
    for retiring in [false, true] {
        let (mut h, start) = inherited_turn(retiring, false).await;
        let id = start["id"].as_str().unwrap();
        let claim = h.p.hub.gate(&format!("put:{SEAT}"));
        let mut running = h.start().await;
        claim.reached().await;
        // The lookup missed. The old holder's delayed publish wins before
        // recovery can publish the configured or unbound fallback.
        h.p.connect("bridge.first")
            .publish(Draft::new("evt.bridge.turn", start.clone()).v(2).id(id))
            .await
            .unwrap();
        claim.open();
        h.check_loop(&mut running).await;
        assert_eq!(
            h.p.hub
                .sent_calls()
                .iter()
                .filter(|(_, key)| key == id)
                .count(),
            2
        );
        let turns = h.events("evt.bridge.turn");
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].body, start);
        assert_eq!(turns[1].body["family"], "claude");
        assert_eq!(turns[1].body["host"], "first");
        assert_eq!(turns[1].body["task"], start["task"]);
        assert_eq!(turns[1].body["ending"]["kind"], "restart");
        assert_eq!(h.events("evt.bridge.note")[0].body["task"], start["task"]);
        running.stop().await.unwrap();
        h.check();
    }
}

#[tokio::test(start_paused = true)]
async fn a_racing_start_supplies_the_expired_notes_task_before_drain() {
    let (mut h, start) = inherited_turn(true, true).await;
    h.change(json!({"dispatch_hold":{"holds":[restart()]}}))
        .await;
    let id = start["id"].as_str().unwrap();
    let claim = h.p.hub.gate(&format!("wrote:{SEAT}"));
    let mut running = h.start().await;
    claim.reached().await;
    h.p.connect("bridge.first")
        .publish(Draft::new("evt.bridge.turn", start.clone()).v(2).id(id))
        .await
        .unwrap();
    claim.open();
    h.check_loop(&mut running).await;

    // The minimal notice gives no task evidence. The winning start does.
    let notices = h.events("evt.bridge.note");
    assert_eq!(notices.len(), 1);
    assert!(notices[0].body.get("task").is_none());
    let turns = h.events("evt.bridge.turn");
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].body["task"], start["task"]);
    assert_eq!(turns[1].body["family"], start["family"]);
    assert_eq!(turns[1].body["ending"]["kind"], "restart");
    assert!(h.record().await.get("serving").is_none());
    assert_eq!(h.events("evt.bridge.drain")[0].body["outcome"], "stopped");
    running.stop().await.unwrap();
    h.check();
}

async fn taskless_admission() -> (H, Value) {
    let (h, start) = inherited_turn(true, true).await;
    h.p.connect("coordinator")
        .send_note(
            "desk",
            Draft::new("note.assign", json!({"text":"work"})).id("admitted"),
        )
        .await
        .unwrap();
    (h, start)
}

#[tokio::test(start_paused = true)]
async fn a_taskless_note_rejects_a_task_on_a_racing_start_even_on_restart() {
    taskless_race(false).await;
}

#[tokio::test(start_paused = true)]
async fn a_taskless_note_rejects_a_task_on_a_racing_notice_even_on_restart() {
    taskless_race(true).await;
}

async fn taskless_race(notice: bool) {
    let (mut h, start) = taskless_admission().await;
    let id = start["id"].as_str().unwrap();
    let first = h.p.connect("bridge.first");
    let claim = h.p.hub.gate(&format!("wrote:{SEAT}"));
    let mut running = h.start().await;
    claim.reached().await;
    let claimed = first.doc_get(SEAT).await.unwrap().unwrap();
    let draft = if notice {
        let ended = json!({"seat":start["seat"],"task":start["task"],"state":"ended",
            "end":"turn","turn":id,"note":"admitted","kind":"note.assign","sender":"coordinator"});
        Draft::new("evt.bridge.note", ended).id(format!("note-{id}"))
    } else {
        Draft::new("evt.bridge.turn", start.clone()).v(2).id(id)
    };
    first.publish(draft).await.unwrap();
    claim.open();
    h.check_loop(&mut running).await;
    assert_eq!(h.record().await["turn"]["id"], id);
    running.stop().await.unwrap();

    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    assert_eq!(
        first.doc_get(SEAT).await.unwrap().unwrap().revision,
        claimed.revision
    );
    assert_eq!(h.events("evt.bridge.turn").len(), usize::from(!notice));
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_taskless_note_rejects_a_task_in_the_seat_before_claiming() {
    for saved_notice in [false, true] {
        let (mut h, start) = taskless_admission().await;
        let first = h.p.connect("bridge.first");
        let mut old = first.doc_get(SEAT).await.unwrap().unwrap();
        if saved_notice {
            old.value["turn"]["notice"] = json!({"seat":start["seat"],"note":"admitted",
                "state":"taken","kind":"note.assign","sender":"coordinator","task":start["task"]});
        } else {
            old.value["turn"]["task"] = start["task"].clone();
        }
        let revision = first
            .doc_update(SEAT, old.value, old.revision)
            .await
            .unwrap();
        let mut running = h.start().await;
        h.check_loop(&mut running).await;
        assert_eq!(
            first.doc_get(SEAT).await.unwrap().unwrap().revision,
            revision
        );
        assert!(h.events("evt.bridge.note").is_empty());
        assert!(h.events("evt.bridge.turn").is_empty());
        running.stop().await.unwrap();
        h.check();
    }
}

#[tokio::test(start_paused = true)]
async fn a_conflicting_start_that_wins_during_claim_does_not_renew_on_retry() {
    let (mut h, mut start) = inherited_turn(true, false).await;
    let first = h.p.connect("bridge.first");
    let claim = h.p.hub.gate(&format!("wrote:{SEAT}"));
    let mut running = h.start().await;
    claim.reached().await;
    let claimed = first.doc_get(SEAT).await.unwrap().unwrap();
    start["notes"][0]["kind"] = json!("build");
    let id = start["id"].as_str().unwrap();
    first
        .publish(Draft::new("evt.bridge.turn", start.clone()).v(2).id(id))
        .await
        .unwrap();
    claim.open();
    h.check_loop(&mut running).await;
    running.stop().await.unwrap();
    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    assert_eq!(
        first.doc_get(SEAT).await.unwrap().unwrap().revision,
        claimed.revision
    );
    assert_eq!(h.events("evt.bridge.turn").len(), 1);
    assert_eq!(h.record().await["turn"]["id"], id);
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn conflicting_starts_leave_the_inbox_alive_without_renewing_the_seat() {
    for field in ["seat", "task", "host", "kind", "seq", "from"] {
        let (mut h, mut start) = inherited_turn(true, false).await;
        let first = h.p.connect("bridge.first");
        let old = first.doc_get(SEAT).await.unwrap().unwrap();
        match field {
            "seat" => start["seat"]["name"] = json!("other"),
            "task" => start["task"]["issue"] = json!(13),
            "host" => start["host"] = json!("bad.host"),
            "kind" => start["notes"][0]["kind"] = json!("build"),
            "seq" => start["notes"][0]["seq"] = json!(999),
            "from" => start["notes"][0]["from"] = json!("owner"),
            _ => unreachable!(),
        }
        first
            .publish(
                Draft::new("evt.bridge.turn", start.clone())
                    .v(2)
                    .id(start["id"].as_str().unwrap()),
            )
            .await
            .unwrap();
        for _ in 0..2 {
            let mut running = h.start().await;
            h.check_loop(&mut running).await;
            assert_eq!(
                first.doc_get(SEAT).await.unwrap().unwrap().revision,
                old.revision,
                "{field}"
            );
            running.stop().await.unwrap();
        }
        assert!(h.events("evt.bridge.note").is_empty());
        assert_eq!(h.events("evt.bridge.turn").len(), 1);
        h.check();
    }
}

#[tokio::test(start_paused = true)]
async fn a_retained_ended_notice_supplies_the_expired_notes_task() {
    let (mut h, start) = inherited_turn(true, true).await;
    let id = start["id"].as_str().unwrap();
    let ended = json!({"seat":start["seat"],"task":start["task"],"state":"ended",
        "end":"turn","turn":id,"note":"admitted","kind":"note.assign","sender":"coordinator"});
    h.p.connect("bridge.first")
        .publish(Draft::new("evt.bridge.note", ended.clone()).id(format!("note-{id}")))
        .await
        .unwrap();
    for _ in 0..2 {
        let mut running = h.start().await;
        h.check_loop(&mut running).await;
        running.stop().await.unwrap();
    }
    let notices = h.events("evt.bridge.note");
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].body, ended);
    let turns = h.events("evt.bridge.turn");
    assert_eq!(turns.len(), 2);
    assert!(turns.iter().all(|t| t.body["task"] == start["task"]));
    h.check();
}

#[cfg(feature = "integration")]
async fn retire_with_a_pending_withdrawal(restart: bool) {
    let mut h = H::new(json!([])).await;
    let other = json!({"kind":"question","id":"q-fedcba98"});
    h.p.connect(&h.p.identity("bridge"))
        .doc_create(
            SEAT,
            json!({"seat":{"kind":"control","name":"desk"},
            "asks":[other,{"kind":"question","id":"q-0123abcd"}]}),
        )
        .await
        .unwrap();
    event_turn(
        &mut h,
        json!({"kind":"evt.roles.question",
        "about":{"ask":"q-0123abcd"},"body":{"type":"withdraw"}}),
    );
    let running = h.start().await;
    h.state("idle", None).await;
    let admitted = h.p.hub.gate(&format!("wrote:{SEAT}"));
    h.send("withdraw").await;
    admitted.reached().await;
    let staged = h.p.hub.gate(&format!("wrote:{SEAT}"));
    admitted.open();
    staged.reached().await;
    let record = h.record().await;
    let id = record["events"][0]["id"].as_str().unwrap();
    let running = if restart {
        running.stop().await.unwrap();
        h.change(json!({})).await;
        h.start().await
    } else {
        h.change(json!({})).await;
        h.p.hub.cut("evt.roles.question", 0);
        staged.open();
        running
    };
    h.p.hub
        .until(|hub| {
            hub.writes()
                .iter()
                .rev()
                .find(|w| w.name == SEAT)
                .is_some_and(|w| {
                    w.value.get("serving").is_none()
                        && w.value.get("retired").is_none()
                        && w.value.get("events").is_none()
                })
        })
        .await;
    let released = h.record().await;
    assert!(released.get("events").is_none());
    assert_eq!(released["asks"], json!([other]));
    let events = h.events("evt.roles.question");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].env.id, id);
    assert_eq!(events[0].body["type"], "withdraw");
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
async fn recover_event(kind: &str, sent: bool, moved: bool) {
    let mut h = H::new(json!([])).await;
    let question = matches!(kind, "question" | "withdraw");
    let subject = if question {
        "evt.roles.question"
    } else {
        "evt.roles.asked"
    };
    let example =
        h.p.contracts
            .examples(&format!("{subject}.v1"))
            .unwrap()
            .0
            .into_iter()
            .find(|e| match kind {
                "question" => e.value["body"]["type"] == "ask",
                "withdraw" => e.value["body"]["type"] == "withdraw",
                _ => e.value["body"]["ask"] == kind,
            })
            .unwrap()
            .value;
    let mut about = example["env"]["about"].clone();
    event_turn(
        &mut h,
        json!({"kind":subject,"about":about,"body":example["body"]}),
    );
    let other = json!({"kind":"question","id":"q-fedcba98"});
    let mut asks = vec![other.clone()];
    if kind == "withdraw" {
        asks.push(json!({"kind":"question","id":about["ask"]}));
    }
    let sender = h.p.identity("bridge");
    let hub = h.p.connect(&sender);
    hub.doc_create(
        SEAT,
        json!({"seat":{"kind":"control","name":"desk"},"asks":asks}),
    )
    .await
    .unwrap();
    let running = h.start().await;
    h.state("idle", None).await;
    let admitted = h.p.hub.gate(&format!("wrote:{SEAT}"));
    h.send("role-event").await;
    admitted.reached().await;
    let staged = h.p.hub.gate(&format!("wrote:{SEAT}"));
    admitted.open();
    staged.reached().await;
    let record = h.record().await;
    let id = record["events"][0]["id"].as_str().unwrap();
    if !question {
        about["ask"] = json!(id);
    }
    assert_eq!(record["asks"][1]["id"], about["ask"]);
    assert!(h.events(subject).is_empty());
    if sent {
        h.p.hub.gate(&format!("put:{SEAT}")).open(); // Authorization.
        let confirming = h.p.hub.gate(&format!("put:{SEAT}"));
        staged.open();
        confirming.reached().await;
        assert_eq!(h.events(subject)[0].env.id, id);
    }
    running.stop().await.unwrap();
    h.opts.roles = h.roles.program().into();
    let mut original = None;
    let running = if moved {
        let mut config = rules(json!([]));
        config["accounts"]["login"]["host"] = json!("second");
        config["seat"][0]["role"] = json!("architect");
        h.change(config).await;
        h.p.clock.advance(chrono::Duration::minutes(3));
        let mut opts = on(&h.opts, "second");
        opts.data_dir.push("second");
        let second = Bridge::start(h.p.connect("bridge.second"), opts, h.p.clock.now(), None)
            .await
            .unwrap();
        if !sent {
            // The original sender is down until the new owner asks it to replay.
            h.p.hub
                .until(|hub| {
                    hub.writes().iter().any(|w| {
                        w.name == format!("doc.bridge.replay.{PLAYED_HOST}")
                            && w.value
                                .as_object()
                                .unwrap()
                                .values()
                                .any(|e| e["request"]["event"] == id)
                    })
                })
                .await;
            assert!(h.events(subject).is_empty());
            original = Some(h.start().await);
        }
        second
    } else {
        h.start().await
    };
    h.p.hub
        .until(|hub| {
            hub.writes()
                .iter()
                .rev()
                .find(|w| w.name == SEAT)
                .is_some_and(|w| w.value.get("events").is_none())
        })
        .await;
    let saved = h.record().await;
    assert_eq!(saved["serving"], if moved { "second" } else { PLAYED_HOST });
    let events = h.events(subject);
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.env.id, id);
    assert_eq!(event.env.sender, sender);
    assert_eq!(event.env.seat.as_deref(), Some("desk"));
    assert_eq!(event.env.role.as_deref(), Some("designer"));
    assert_eq!(json!(event.env.about), about);
    assert_eq!(event.body, example["body"]);
    assert_eq!(
        h.p.hub
            .sent_calls()
            .iter()
            .filter(|(_, call)| call == id)
            .count(),
        1
    );
    // Check this bridge's output before injecting a worker bridge's report.
    // The player attributes all bridge identities' outputs to this unit.
    h.check();
    if kind != "withdraw" {
        assert_eq!(saved["asks"], record["asks"]);
        assert_eq!(saved["asks"].as_array().unwrap().len(), 2);
        assert_eq!(saved["asks"][1]["kind"], kind);
        let contract = if question {
            "note.answer.v1"
        } else {
            "note.report.v1"
        };
        let mut answer =
            h.p.contracts
                .examples(contract)
                .unwrap()
                .0
                .into_iter()
                .find(|e| question || e.value["body"]["of"] == kind)
                .unwrap()
                .value;
        answer["env"]["about"] = about.clone();
        if !question {
            answer["body"]["ask"] = about["ask"].clone();
        }
        h.p.seat = "desk".into();
        let (_, place) = h.p.give(&answer, false).unwrap();
        h.ack(&place).await;
    }
    assert_eq!(h.record().await["asks"], json!([other]));
    running.stop().await.unwrap();
    if let Some(original) = original {
        original.stop().await.unwrap();
    }
    assert!(h.p.hub.refused_reads().is_empty());
}

#[cfg(feature = "integration")]
async fn replay_after_cut(sent: bool, moved: bool) {
    let mut h = H::new(json!([])).await;
    h.roles.answer("assign.json").unwrap();
    let builder = h.p.connect(&h.p.identity("builder"));
    let mut requests = builder.requests("builder").await.unwrap();
    let running = h.start().await;
    h.state("idle", None).await;
    let admitted = h.p.hub.gate(&format!("wrote:{SEAT}"));
    let place = h.send("replay-ask").await;
    admitted.reached().await;
    let journaled = h.p.hub.gate(&format!("wrote:{SEAT}"));
    admitted.open();
    journaled.reached().await;
    let ask = h.record().await["asks"][0].clone();
    assert!(h.events("req.builder.run").is_empty());
    if sent {
        journaled.open();
        let first = h.next_delivery(&mut requests).await;
        assert_eq!(first.message.as_ref().unwrap().env.id, ask["id"]);
        // Taken and acted on, but the reply never reached the bridge.
        first.ack().await.unwrap();
    }
    running.stop().await.unwrap();
    let mut replacement = None;
    let start_replacement = |h: &H| {
        let mut opts = on(&h.opts, "second");
        opts.data_dir.push("second");
        Bridge::start(h.p.connect("bridge.second"), opts, h.p.clock.now(), None)
    };
    if moved {
        let mut config = rules(json!([]));
        config["accounts"]["login"]["host"] = json!("second");
        h.change(config).await;
        if sent {
            // The new host claims an expired lease while the sender is
            // still down. The sender must pick up the outstanding replay.
            h.p.clock.advance(chrono::Duration::minutes(3));
            replacement = Some(start_replacement(&h).await.unwrap());
            h.p.hub
                .until(|hub| {
                    hub.writes().iter().any(|w| {
                        w.name == format!("doc.bridge.replay.{PLAYED_HOST}")
                            && w.value
                                .as_object()
                                .unwrap()
                                .values()
                                .any(|entry| entry["request"]["id"] == ask["id"])
                    })
                })
                .await;
        }
    }
    let mut running = h.start().await;
    if moved && !sent {
        // In the opposite order the sender releases the retired seat
        // before the new host takes it.
        h.check_loop(&mut running).await;
        assert!(h.record().await.get("serving").is_none());
        replacement = Some(start_replacement(&h).await.unwrap());
    }
    let retried = h.next_delivery(&mut requests).await;
    let m = retried.message.as_ref().unwrap();
    assert_eq!(m.env.v, 2);
    assert_eq!(m.env.id, ask["id"]);
    assert_eq!(m.body, ask["request"]["body"]);
    assert_eq!(m.env.sender, h.p.identity("bridge"));
    assert_eq!(m.env.seat.as_deref(), Some("desk"));
    assert_eq!(m.env.role.as_deref(), Some("designer"));
    if sent {
        assert_eq!(m.env.fixed(), h.events("req.builder.run")[0].env.fixed());
    }
    assert_eq!(
        m.env.about.as_ref().unwrap().ask.as_deref(),
        Some(m.env.id.as_str())
    );
    h.roles.answer(CLEAN).unwrap();
    let queued = h.send_task("after-replay").await;
    let reply = if sent {
        json!({"id":m.env.id,"state":"accepted","value":{"id":m.body["id"]},"repeated":true})
    } else {
        kit::Reply::refused("no builder").body(&m.env.id)
    };
    builder.answer(m, reply).await.unwrap();
    retried.ack().await.unwrap();
    h.p.hub
        .until(|hub| {
            hub.writes()
                .iter()
                .rev()
                .find(|w| w.name == SEAT)
                .is_some_and(|w| w.value["asks"][0].get("request").is_none())
        })
        .await;
    h.ack(&place).await;
    assert_eq!(
        h.record().await["asks"].as_array().unwrap().len(),
        usize::from(sent)
    );
    if sent {
        let mut answer = ready_pass(&h);
        answer["env"]["about"]["ask"] = ask["id"].clone();
        let desk = json!({"kind":"control","name":"desk"});
        let id = ask["id"].as_str().unwrap();
        tester_wrote(&h.p, &desk, id, &answer["body"]).await;
        h.p.seat = "desk".into();
        let (_, place) = h.p.give(&answer, false).unwrap();
        h.ack(&place).await;
    }
    h.ack(&queued).await;
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 2 + usize::from(sent));
    assert_eq!(
        runs.last().unwrap()["request"]["notes"][0]["note"]["env"]["id"],
        "after-replay"
    );
    if let Some(second) = replacement {
        assert_eq!(h.record().await["serving"], "second");
        second.stop().await.unwrap();
    }
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn an_end_decided_or_published_as_v2_is_not_published_again_as_v3_after_a_restart() {
    let _tree = scope::shared(&contracts(), false);
    for prior in [None, Some(2), Some(3)] {
        let mut h = H::new(json!([])).await;
        let bridge = h.p.connect(&h.p.identity("bridge"));
        let seat = json!({"kind":"control","name":"desk"});
        let id = format!("20261219T120000Z-{PLAYED_HOST}-desk-1");
        let end = json!({"phase":"ended","id":id,"host":PLAYED_HOST,"seat":seat,"role":"designer",
            "family":"gpt","can_write":false,"notes":[{"id":"old"}],
            "started_at":"20261219T120000Z","ended_at":"20261219T120100Z","duration_ms":60000,
            "outcome":"clean"});
        let row = json!({"id":"evt-end","body":end,"model_ran":false,"published":false});
        let doc = json!({"seat":seat,"serving":PLAYED_HOST,"turns":[row]});
        bridge.doc_create(SEAT, doc).await.unwrap();
        if let Some(v) = prior {
            let draft = Draft::new("evt.bridge.turn", end.clone())
                .v(v)
                .id("evt-end");
            bridge.publish(draft).await.unwrap();
        }
        let mut running = h.start().await;
        h.p.hub
            .until(|hub| {
                hub.writes()
                    .iter()
                    .rev()
                    .find(|w| w.name == SEAT)
                    .is_some_and(|w| w.value["turns"][0]["published"] == true)
            })
            .await;
        h.check_loop(&mut running).await;
        running.stop().await.unwrap();

        let mut running = h.start().await;
        h.check_loop(&mut running).await;
        let turns = h.events("evt.bridge.turn");
        assert_eq!(turns.len(), 1, "{prior:?}");
        assert_eq!(turns[0].env.id, "evt-end");
        assert_eq!(turns[0].env.v, prior.unwrap_or(3));
        assert_eq!(turns[0].body, end);
        assert_eq!(h.record().await["turns"][0]["published"], true);
        running.stop().await.unwrap();
        h.check();
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_end_in_a_seat_record_is_published_once_as_v3() {
    let mut h = H::new(json!([])).await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let seat = json!({"kind":"control","name":"desk"});
    let id = format!("20261219T120000Z-{PLAYED_HOST}-desk-1");
    let why = "provider refused: safety";
    let ending = json!({"kind":"refused","why":why});
    let end = json!({"phase":"failed","id":id,"host":PLAYED_HOST,"seat":seat,"role":"designer",
        "family":"gpt","can_write":false,"notes":[{"id":"old"}],
        "started_at":"20261219T120000Z","ended_at":"20261219T120100Z","duration_ms":60000,
        "outcome":"failed","ending":ending,"error":why});
    let row = json!({"id":"evt-refused","body":end,"model_ran":false,"published":false});
    let doc = json!({"seat":seat,"serving":PLAYED_HOST,"turns":[row]});
    bridge.doc_create(SEAT, doc).await.unwrap();
    let mut running = h.start().await;
    h.p.hub
        .until(|hub| {
            hub.writes()
                .iter()
                .rev()
                .find(|w| w.name == SEAT)
                .is_some_and(|w| w.value["turns"][0]["published"] == true)
        })
        .await;
    h.check_loop(&mut running).await;
    running.stop().await.unwrap();

    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    let turns = h.events("evt.bridge.turn");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].env.id, "evt-refused");
    assert_eq!(turns[0].env.v, 3);
    assert_eq!(turns[0].body["ending"], ending);
    assert_eq!(turns[0].body["error"], why);
    assert_eq!(h.record().await["turns"][0]["published"], true);
    running.stop().await.unwrap();
    h.check();
}

include!("../../../ci/v3-unit.rs");
