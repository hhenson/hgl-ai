//! The real lander and the real receiver land tasks on a live Forgejo and hub
//! (hgl-ai#3358, hgl-ai#3614), in one run for each kind of mark (hgl-ai#7138).
//! README.md says what is real, what is played and why this is in neither unit's
//! suite. `run.sh` starts it.
use futures::StreamExt;
use hgl_ai_kit::{
    About, Answer, Deliveries, Draft, Hub, Message, UtcClock,
    hub::{Doc, nats::NatsHub},
    testing::{
        contract::pack,
        layout::{LaidOut, Layout},
    },
};
use serde_json::{Value, json};
use std::{
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::pipe,
    process::{Child, Command},
};

#[path = "landing/forge.rs"]
mod forge;
#[path = "landing/peers.rs"]
mod peers;
#[path = "landing/release.rs"]
mod release;
#[path = "landing/scoped.rs"]
mod scoped;
#[path = "landing/tasks.rs"]
mod tasks;
use forge::{Forge, MAIN, MARK};
use scoped::Marks;
use tasks::{Farm, REPO};

const BRIDGE: &str = "bridge.host-a";
const UNITS: [&str; 2] = ["demo", "extra"];
const HOOKS: &str = include_str!("../../../units/forge/README.md");
/// One row for the repository: it names no task and no unit.
const READY: &str = "[[forge.ready]]\nrepo = \"demo\"\nwriter_id = 3\n\
    [[forge.ready.scope]]\nlabel = \"unit:{unit}\"\npaths = [\"units/{unit}/\"]\n";

/// What a program prints, which must succeed. It has no input.
async fn ok(cmd: &mut Command) -> String {
    output(cmd.stdin(Stdio::null())).await
}

/// The same, with the input that the command has. The wait never holds the thread, so
/// the guard can stop a program that hangs.
async fn output(cmd: &mut Command) -> String {
    let out = cmd.kill_on_drop(true).output().await.unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    let program = cmd.as_std().get_program();
    assert!(out.status.success(), "{program:?}: {error}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn put(path: &Path, text: &str, mode: u32) {
    use std::io::Write;
    let mut new = std::fs::OpenOptions::new();
    let mut file = new
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

fn private(path: &Path, text: &str) {
    put(path, text, 0o600);
}

/// A program of the two units, in the pack that this test runs from.
fn program(name: &str) -> PathBuf {
    pack().expect("a pack").join("bin").join(name)
}

/// A path as one word of a shell script.
fn quoted(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', r"'\''"))
}

/// Prints the programs' logs unless the test came to its end.
struct Logs(PathBuf, bool);

impl Drop for Logs {
    fn drop(&mut self) {
        if self.1 {
            return;
        }
        for name in [
            "lander.log",
            "adaptor.log",
            "adaptor-again.log",
            "forgejo.log",
            "state/receiver.log",
        ] {
            let text = std::fs::read_to_string(self.0.join(name)).unwrap_or_default();
            eprintln!("--- {name}\n{text}");
        }
    }
}

/// Run one of the two programs with its part of the host file.
fn start(root: &Path, name: &str, path: &Path, args: &[&str]) -> Child {
    let log = std::fs::File::create(root.join(format!("{name}.log"))).unwrap();
    Command::new(path)
        .args(args)
        .env("HGL_AI_HOST_FILE", root.join(format!("{name}.toml")))
        .env("HOME", root)
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// Every event of the hub, in order, and the gates' verdicts among them.
struct Events(Deliveries, Vec<Value>);

impl Events {
    /// The next event that `wanted` takes. A refusal of the ask ends the test.
    async fn until(&mut self, what: &str, wanted: impl Fn(&Message) -> bool) -> Message {
        loop {
            let delivery = self.0.next().await.unwrap().unwrap();
            delivery.ack().await.unwrap();
            let m = delivery.message.unwrap();
            eprintln!("{} {} {}", m.place.seq, m.env.kind, m.body["kind"]);
            if m.env.kind == "evt.lander.status" {
                eprintln!("lander: {}", m.body["summary"]);
                for line in m.body["lines"].as_array().unwrap() {
                    if line["status"] != "holds" {
                        eprintln!("  {}: {}", line["name"], line["record"]);
                    }
                }
            }
            assert_ne!(m.env.kind, "evt.lander.refused", "{}", m.body);
            if m.env.kind == "evt.tester.verdict" {
                self.1.push(m.body.clone());
            }
            if wanted(&m) {
                eprintln!("{what}: {} at {}", m.env.kind, m.place.seq);
                return m;
            }
        }
    }

    /// The units whose gate has run on this head.
    fn gated(&self, head: &str) -> Vec<&str> {
        let of_head = self.1.iter().filter(|verdict| verdict["head"] == head);
        of_head
            .map(|verdict| verdict["unit"].as_str().unwrap())
            .collect()
    }
}

/// The first state of a document that `wanted` takes.
async fn document(hub: &NatsHub, name: &str, wanted: impl Fn(&Value) -> bool) -> Doc {
    let mut states = hub.doc_watch(name).await.unwrap();
    loop {
        let doc = states.next().await.unwrap().unwrap();
        if wanted(&doc.value) {
            return doc;
        }
    }
}

/// Install the receiver as the forge's README has it, with a barrier before it.
/// The barrier holds the next push of `main` until the test opens it, and then no
/// other while `once` is there. It returns the end that opens it.
async fn install(root: &Path, forge: &Forge, hub: &LaidOut, marks: Marks) -> pipe::Sender {
    let dir = root.display();
    let state = root.join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let file = root.join("receiver.toml");
    private(
        &file,
        &format!(
            "[receiver]\nlander = 2\nrepositories = \"{dir}/repos\"\ndatabase = \"{dir}/forge.db\"\n\
             landing_settings = \"{dir}/landing.toml\"\n{more}\
             [receiver.hub]\nurl = \"{url}\"\ncredential = \"{dir}/receiver.key\"\n",
            more = marks.receiver(),
            url = hub.url(),
        ),
    );
    let mut init = Command::new(program("hgl-ai-forge"));
    init.args(["receive", "--config"]).arg(&file);
    init.arg("--state")
        .arg(&state)
        .args(["--push", "1", "init", "1"]);
    ok(&mut init).await;
    let hooks = forge.bare().join("hooks");
    for name in ["reference-transaction", "pre-receive.d/receiver"] {
        let (_, after) = HOOKS
            .split_once(&format!("`hooks/{name}`:\n\n```sh\n"))
            .unwrap();
        let (hook, _) = after.split_once("```").unwrap();
        let hook = hook.replace("FILE", &quoted(&file));
        put(
            &hooks.join(name),
            &hook.replace("STATE", &quoted(&state)),
            0o755,
        );
    }
    ok(Command::new("mkfifo")
        .arg(root.join("held"))
        .arg(root.join("open")))
    .await;
    let [once, held, open] = ["once", "held", "open"].map(|name| quoted(&root.join(name)));
    let barrier = format!(
        "#!/bin/sh\ncase $(cat) in *{MAIN}*) ;; *) exit 0 ;; esac\n\
         mkdir {once} 2>/dev/null || exit 0\necho held > {held}\nread x < {open}\n"
    );
    put(&hooks.join("pre-receive.d/barrier"), &barrier, 0o755);
    // Open for reading too, and held to the end: neither the open nor a write waits for
    // the hook, which can end before it reads.
    let mut open = pipe::OpenOptions::new();
    open.read_write(true)
        .open_sender(root.join("open"))
        .unwrap()
}

/// The lander's second host: a bare repository. It returns where that says each commit
/// that its `main` moves to.
async fn second_host(root: &Path, forge: &Forge) -> pipe::Receiver {
    let bare = forge.second();
    ok(Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&bare))
    .await;
    let moved = root.join("moved");
    ok(Command::new("mkfifo").arg(&moved)).await;
    let hook = format!(
        "#!/bin/sh\nwhile read old new ref; do\n\
         [ \"$ref\" != {MAIN} ] || echo \"$new\" > {}\ndone\n",
        quoted(&moved)
    );
    put(&bare.join("hooks/post-receive"), &hook, 0o755);
    // Open for writing too, so that the hook never waits for the test.
    let mut open = pipe::OpenOptions::new();
    open.read_write(true).open_receiver(moved).unwrap()
}

/// What a program says of itself. It logs little: its health has its troubles.
async fn health(operator: &NatsHub, unit: &str) {
    let ask = Draft::new(format!("req.{unit}.health"), json!({}));
    let until = operator.clock().now() + Duration::from_secs(5);
    match operator.request(ask, until).await {
        Ok(Answer::Reply(m)) => eprintln!("--- {unit} health\n{:#}", m.body),
        other => eprintln!("--- {unit} health\n{other:?}"),
    }
}

/// From a checkout this test packs itself and has the tester run the pack. The runs
/// share nothing and go one after the other, so that none slows the checks of another.
#[tokio::test]
async fn the_lander_and_the_receiver_land_tasks_by_each_kind_of_mark() {
    if pack().is_none() {
        return release::run().await;
    }
    let guard = std::env::var("LANDING_GUARD").map_or(780, |s| s.parse().unwrap());
    let (guard, started) = (Duration::from_secs(guard), tokio::time::Instant::now());
    for marks in [Marks::Strict, Marks::Units, Marks::Repository] {
        eprintln!("=== {marks:?}");
        guarded(marks, guard.saturating_sub(started.elapsed())).await;
    }
}

/// One run, with a directory and servers of its own. `left`: what the earlier runs left
/// of the guard, which is one for all, as the step has one time limit.
async fn guarded(marks: Marks, left: Duration) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut logs = Logs(root.into(), false);
    let (operator, forge) = (OnceLock::new(), OnceLock::new());
    let mut landing = Box::pin(land(root, marks, &operator, &forge));
    // Only a hang guard, over the start of the servers too: nothing depends on a time.
    // The programs live in `landing`, so they still answer here.
    tokio::select! {
        () = tokio::time::sleep(left) => {
            match operator.get() {
                Some(operator) => {
                    health(operator, "lander").await;
                    health(operator, "forge").await;
                }
                None => eprintln!("--- the hub is not up"),
            }
            match forge.get() {
                Some(forge) => eprintln!("--- the mark is at {:?}", forge_ref(forge, MARK).await),
                None => eprintln!("--- Forgejo is not ready"),
            }
            panic!("{marks:?}: not over in the {left:?} left to it");
        }
        () = &mut landing => logs.1 = true,
    }
}

/// Start the servers and the programs, and land the tasks. The caller has the operator
/// and the forge as soon as they are there, for what it prints of a hung run.
async fn land(root: &Path, marks: Marks, operator: &OnceLock<NatsHub>, forge: &OnceLock<Forge>) {
    std::fs::create_dir(root.join("bin")).unwrap();
    let on_path = root.join("bin/hgl-ai-forge");
    std::os::unix::fs::symlink(program("hgl-ai-forge"), on_path).unwrap();

    // The hub, with the rights that the contracts give.
    let contracts = hgl_ai_kit::testing::contract::root().join("contracts");
    let layout = Layout::read(&contracts).unwrap();
    // The builder and the tester, on this host where each host has one.
    let [builder, tester] = ["builder", "tester"].map(|unit| {
        let own = layout.units.iter().find(|u| u.unit == unit).unwrap();
        let id = own.identity.clone().unwrap();
        if own.per_host {
            format!("{id}.{}", peers::HOST)
        } else {
            id
        }
    });
    let identities = [
        "lander",
        "forge",
        "receiver",
        "coordinator",
        "rules",
        &builder,
        &tester,
        "state",
        "operator",
        BRIDGE,
    ];
    let hub = LaidOut::start(&layout, &identities).await;
    for who in ["lander", "forge", "receiver"] {
        private(
            &root.join(format!("{who}.key")),
            &hub.credential(who).render(),
        );
    }
    let connect = async |who: &str| hub.connect(who, Arc::new(UtcClock)).await.unwrap();
    let (state, bridge) = (connect("state").await, connect(BRIDGE).await);
    assert!(operator.set(connect("operator").await).is_ok());
    let rules = connect("rules").await;
    rules
        .doc_create("doc.rules.rules", peers::rules())
        .await
        .unwrap();
    let events = Events(
        state.consume("observe", &["evt.>".into()]).await.unwrap(),
        Vec::new(),
    );

    // The repository: a protected main with what the marks need, and the labels.
    let (started, mut server) = Forge::start(root).await;
    let forge = forge.get_or_init(|| started);
    forge
        .api("owner", "POST", "user/repos", json!({"name": "demo"}))
        .await;
    for who in ["lander", "writer"] {
        let path = format!("{REPO}/collaborators/{who}");
        forge
            .api("owner", "PUT", &path, json!({"permission": "write"}))
            .await;
    }
    let files = marks.files();
    let files: Vec<_> = files
        .iter()
        .map(|(path, text)| (&**path, &**text))
        .collect();
    let main = forge.commit("owner", None, &files).await;
    forge.push("owner", &main, MAIN).await;
    forge.recorded().await;
    let rule = json!({"rule_name": "main", "enable_push": true,
        "enable_push_whitelist": true, "push_whitelist_usernames": ["lander"]});
    forge
        .api("owner", "POST", &format!("{REPO}/branch_protections"), rule)
        .await;
    let units = UNITS.map(|unit| format!("unit:{unit}"));
    let others = ["complexity:complex", "risk:ordinary", "tier-2"];
    for name in units.iter().map(String::as_str).chain(others) {
        let label = json!({"name": name, "color": "#00aabb"});
        forge
            .api("owner", "POST", &format!("{REPO}/labels"), label)
            .await;
    }

    // Both programs read the same landing settings, as on one host.
    private(&root.join("landing.toml"), &marks.landing());
    let mut open = install(root, forge, &hub, marks).await;

    // The forge's adaptor, with its webhook.
    let hook = format!("http://{}/hook", forge::address(2));
    let secret = ok(Command::new("forgejo").args(["generate", "secret", "SECRET_KEY"])).await;
    private(&root.join("hook.secret"), &secret);
    let subscribed = [
        "issues",
        "issue_label",
        "issue_comment",
        "pull_request",
        "pull_request_comment",
        "pull_request_label",
        "pull_request_sync",
        "pull_request_review",
    ];
    let dir = root.display();
    private(
        &root.join("adaptor.toml"),
        &format!(
            "[forge]\nurl = \"{hook}\"\nevents = {subscribed:?}\nsecret_file = \"{dir}/hook.secret\"\n\
             token_file = \"{dir}/writer.token\"\napi_base = \"http://{}/api/v1\"\nowner = \"owner\"\n\
             repositories = [\"demo\"]\nmain_branch = \"main\"\nreview_bot = \"advisory\"\n\
             [forge.hub]\nurl = \"{url}\"\ncredential = \"{dir}/forge.key\"\n\
             {READY}",
            forge.at,
            url = hub.url(),
        ),
    );
    let made = json!({"type": "forgejo", "active": true, "events": subscribed,
        "config": {"url": hook, "content_type": "json", "secret": secret}});
    forge
        .api("owner", "POST", &format!("{REPO}/hooks"), made)
        .await;
    let mut adaptor = start(root, "adaptor", &program("hgl-ai-forge"), &[]);

    // The lander, with its second host.
    let second = second_host(root, forge).await;
    private(
        &root.join("lander.toml"),
        &format!(
            "[lander]\n{more}landing = \"{dir}/landing.toml\"\nfull_name = \"owner/{{repo}}\"\n\
             hub = {{ url = \"{url}\", credential = \"{dir}/lander.key\" }}\n\
             forge = {{ url = \"http://{at}/owner/{{repo}}.git\", credential = \"{dir}/lander.auth\" }}\n\
             mirror = {{ url = \"{dir}/second/{{repo}}.git\" }}\n\
             [lander.figures]\nretry_seconds = 1\nrecheck_seconds = 5\n",
            more = marks.lander(),
            url = hub.url(),
            at = forge.at,
        ),
    );
    let mut lander = start(root, "lander", &program("hgl-ai-lander"), &["serve"]);
    let gate = peers::gate(connect(&builder).await, connect(&tester).await, forge);
    let mut farm = Farm {
        forge,
        marks,
        second,
        events,
        state,
        bridge,
        coordinator: connect("coordinator").await,
    };

    let landing = async {
        // From here on it takes a webhook.
        farm.events
            .until("the adaptor serves", |m| m.env.kind == "evt.forge.up")
            .await;
        if marks != Marks::Strict {
            return Box::pin(scoped::land(root, &hub, &mut farm, &mut open)).await;
        }
        let first = farm.start("demo", "a").await;
        farm.ask(&first).await;

        // The lander has read everything and pushes. An event comes first.
        pushes(root, &mut farm.events).await;
        let fence = forge_ref(forge, MARK)
            .await
            .expect("the lander's fence passed the receiver");
        let other = About {
            repo: Some("other".into()),
            issue: Some(9),
            head: Some(first.head.clone()),
            ..Default::default()
        };
        let late = farm
            .bridge
            .publish(peers::turn(&other, &first.main))
            .await
            .unwrap()
            .place;
        assert_eq!(forge_ref(forge, MAIN).await.as_ref(), Some(&first.main));
        open.write_all(b"go\n").await.unwrap();

        let merge = farm.landed(&first).await;
        farm.closed(&first, &merge).await;

        // Both attempts are counted, the refusal by the place that was late.
        let counted = |v: &Value| v["counted"].as_array().is_some_and(|c| c.len() == 2);
        let dispatch = document(&farm.state, "doc.lander.dispatch.demo", counted).await;
        let [refused, taken] = [0, 1].map(|n| dispatch.value["counted"][n].clone());
        let passed = &refused["outcome"]["hub"];
        assert_eq!(passed["subject"], "evt.bridge.turn", "{refused}");
        assert_eq!(
            (&passed["stream"], &passed["found"]),
            (&json!("EVT"), &json!(late.seq))
        );
        assert!(passed["after"].as_u64().unwrap() < late.seq);
        assert_eq!(taken["outcome"], "landed");

        // The attempt that landed is a mark of the forge, after the fence. The
        // refused one is not.
        let stated = stated(forge, &fence).await;
        let of = |n: &Value| stated.iter().find(|a| a["nonce"] == n["nonce"]);
        let attempt = of(&taken).expect("the mark of the landing");
        assert_eq!(
            (&attempt["v"], &attempt["land"]["by"]),
            (&json!(1), &json!("rules"))
        );
        assert_eq!(attempt["land"]["head"], *first.head);
        assert!(of(&refused).is_none(), "{stated:?}");

        // Another task, of another unit: the same programs and the same settings.
        let second = farm.start("extra", "b").await;
        assert_ne!(second.main, first.main);
        // The adaptor is away while it lands, and catches up when it starts.
        std::fs::remove_dir(root.join("once")).unwrap();
        farm.ask(&second).await;
        pushes(root, &mut farm.events).await;
        adaptor.kill().await.unwrap();
        open.write_all(b"go\n").await.unwrap();
        let merge = farm.landed(&second).await;
        std::fs::copy(root.join("adaptor.toml"), root.join("adaptor-again.toml")).unwrap();
        adaptor = start(root, "adaptor-again", &program("hgl-ai-forge"), &[]);
        farm.closed(&second, &merge).await;
        let up = |m: &Message| {
            assert_ne!(m.body["kind"], "issue-opened", "{:?}", m.env.about);
            m.env.kind == "evt.forge.up"
        };
        farm.events.until("the adaptor serves again", up).await;
        assert!(adaptor.try_wait().unwrap().is_none(), "the adaptor ended");
    };
    tokio::select! {
        ended = lander.wait() => panic!("the lander ended: {ended:?}"),
        ended = server.wait() => panic!("Forgejo ended: {ended:?}"),
        () = gate => panic!("the played builder ended"),
        () = landing => {}
    }
}

/// Until the barrier holds a push of `main`.
async fn pushes(root: &Path, events: &mut Events) {
    let held = pipe::OpenOptions::new().open_receiver(root.join("held"));
    let mut held = held.unwrap();
    let mut said = [0; 5];
    tokio::select! {
        read = held.read_exact(&mut said) => assert_eq!(read.unwrap(), 5),
        m = events.until("never", |_| false) => panic!("{}", m.body),
    }
}

/// The attempts that the forge's marks after `fence` state.
async fn stated(forge: &Forge, fence: &str) -> Vec<Value> {
    let after = format!("{fence}..{MARK}");
    let marks = forge.stored(&["log", "--format=%B", &after]).await;
    let lines = marks.lines();
    lines.filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// Where a ref of the forge's repository is.
async fn forge_ref(forge: &Forge, name: &str) -> Option<String> {
    let mut git = Command::new("git");
    git.arg("--git-dir").arg(forge.bare());
    let out = git
        .args(["rev-parse", "--verify", "-q", name])
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    let at = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    out.status.success().then_some(at)
}
