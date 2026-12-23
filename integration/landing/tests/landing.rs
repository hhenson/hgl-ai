//! The real lander and the real receiver land one change on a live Forgejo and
//! hub (hgl-ai#3358). README.md says what is real, what is played and why this
//! is in neither unit's suite. `run.sh` starts it.
use futures::StreamExt;
use hgl_ai_kit::{
    About, Answer, Deliveries, Draft, Hub, Message, Reply, State, UtcClock,
    hub::{Doc, nats::NatsHub},
    testing::{
        contract::pack,
        layout::{LaidOut, Layout},
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncReadExt, net::unix::pipe, process::Child};

#[path = "landing/forge.rs"]
mod forge;
#[path = "landing/peers.rs"]
mod peers;
#[path = "landing/release.rs"]
mod release;
use forge::{Forge, MAIN, MARK};

const BRANCH: &str = "tasks/demo-1";
const BRIDGE: &str = "bridge.host-a";
const RECIPE: &str = "repo = \"demo\"\n";
const HOOKS: &str = include_str!("../../../units/forge/README.md");
const LANDING: &str = "[landing]\noverriders=['operator']\n[github.gate.demo]\ntier3_paths=[]\n\
    [github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n";

fn ok(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}: {error}", cmd.get_program());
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
    tokio::process::Command::new(path)
        .args(args)
        .env("HGL_AI_HOST_FILE", root.join(format!("{name}.toml")))
        .env("HOME", root)
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// Every event of the hub, in order.
struct Events(Deliveries);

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
            if wanted(&m) {
                eprintln!("{what}: {} at {}", m.env.kind, m.place.seq);
                return m;
            }
        }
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
/// The barrier holds the first push of `main` until the test opens it.
fn install(root: &Path, forge: &Forge, hub: &LaidOut) {
    let dir = root.display();
    let state = root.join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let file = root.join("receiver.toml");
    private(
        &file,
        &format!(
            "[receiver]\nlander = 2\nrepositories = \"{dir}/repos\"\ndatabase = \"{dir}/forge.db\"\n\
             landing_settings = \"{dir}/landing.toml\"\n\
             [receiver.hub]\nurl = \"{}\"\ncredential = \"{dir}/receiver.key\"\n",
            hub.url()
        ),
    );
    let mut init = Command::new(program("hgl-ai-forge"));
    init.args(["receive", "--config"]).arg(&file);
    init.arg("--state")
        .arg(&state)
        .args(["--push", "1", "init", "1"]);
    ok(&mut init);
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
        .arg(root.join("open")));
    let [once, held, open] = ["once", "held", "open"].map(|name| quoted(&root.join(name)));
    let barrier = format!(
        "#!/bin/sh\ncase $(cat) in *{MAIN}*) ;; *) exit 0 ;; esac\n\
         mkdir {once} 2>/dev/null || exit 0\necho held > {held}\nread x < {open}\n"
    );
    put(&hooks.join("pre-receive.d/barrier"), &barrier, 0o755);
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

/// From a checkout this test packs itself and has the tester run the pack.
#[tokio::test]
async fn the_lander_and_the_receiver_land_a_change_together() {
    if pack().is_none() {
        return release::run();
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut logs = Logs(root.into(), false);
    std::fs::create_dir(root.join("bin")).unwrap();
    let on_path = root.join("bin/hgl-ai-forge");
    std::os::unix::fs::symlink(program("hgl-ai-forge"), on_path).unwrap();

    // The hub, with the rights that the contracts give.
    let contracts = hgl_ai_kit::testing::contract::root().join("contracts");
    let layout = Layout::read(&contracts).unwrap();
    let identities = [
        "lander",
        "forge",
        "receiver",
        "coordinator",
        "rules",
        "builder",
        "tester",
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
    let connect = async |who| hub.connect(who, Arc::new(UtcClock)).await.unwrap();
    let (state, bridge) = (connect("state").await, connect(BRIDGE).await);
    let operator = connect("operator").await;
    let rules = connect("rules").await;
    rules
        .doc_create("doc.rules.rules", peers::rules())
        .await
        .unwrap();
    let mut events = Events(state.consume("observe", &["evt.>".into()]).await.unwrap());

    // The repository: a protected main, a task and its branch.
    let (forge, mut server) = Forge::start(root).await;
    let repo = "repos/owner/demo";
    forge
        .api("owner", "POST", "user/repos", json!({"name": "demo"}))
        .await;
    for who in ["lander", "writer"] {
        let path = format!("{repo}/collaborators/{who}");
        forge
            .api("owner", "PUT", &path, json!({"permission": "write"}))
            .await;
    }
    let main = forge.commit("owner", &[], &[("a", "1\n"), ("tests.toml", RECIPE)]);
    forge.push("owner", &main, MAIN);
    let files = [("a", "1\n"), ("b", "2\n"), ("tests.toml", RECIPE)];
    let head = forge.commit("writer", &[&main], &files);
    let tree = forge.git("writer", &["rev-parse", &format!("{head}^{{tree}}")]);
    forge.push("writer", &head, &format!("refs/heads/{BRANCH}"));
    forge.recorded();
    let rule = json!({"rule_name": "main", "enable_push": true,
        "enable_push_whitelist": true, "push_whitelist_usernames": ["lander"]});
    forge
        .api("owner", "POST", &format!("{repo}/branch_protections"), rule)
        .await;
    let mut labels = Vec::new();
    for name in ["unit:demo", "complexity:complex", "risk:ordinary", "tier-2"] {
        let label = json!({"name": name, "color": "#00aabb"});
        let made = forge
            .api("owner", "POST", &format!("{repo}/labels"), label)
            .await;
        labels.push(made["id"].clone());
    }
    let tier = labels.pop();
    let task = json!({"title": "Add b", "body": "The task.", "labels": labels});
    let task = forge
        .api("owner", "POST", &format!("{repo}/issues"), task)
        .await;
    assert_eq!(task["number"], 1);

    // Both programs read the same landing settings, as on one host.
    private(&root.join("landing.toml"), LANDING);
    install(root, &forge, &hub);

    // The forge's adaptor, with its webhook.
    let hook = format!("http://{}/hook", forge::address(2));
    let secret = ok(Command::new("forgejo").args(["generate", "secret", "SECRET_KEY"]));
    private(&root.join("hook.secret"), &secret);
    let subscribed = [
        "issues",
        "issue_label",
        "issue_comment",
        "pull_request",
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
             [[forge.ready]]\nrepo = \"demo\"\nissue = 1\nbranch = \"{BRANCH}\"\nbridge = \"{BRIDGE}\"\n\
             label = \"unit:demo\"\npaths = [\"units/demo/\"]\nwriter_id = 3\n",
            forge.at,
            url = hub.url(),
        ),
    );
    let made = json!({"type": "forgejo", "active": true, "events": subscribed,
        "config": {"url": hook, "content_type": "json", "secret": secret}});
    forge
        .api("owner", "POST", &format!("{repo}/hooks"), made)
        .await;
    let mut adaptor = start(root, "adaptor", &program("hgl-ai-forge"), &[]);

    // The lander. Its second host is a bare repository.
    ok(Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(root.join("second/demo.git")));
    private(
        &root.join("lander.toml"),
        &format!(
            "[lander]\nlanding = \"{dir}/landing.toml\"\nfull_name = \"owner/{{repo}}\"\n\
             hub = {{ url = \"{}\", credential = \"{dir}/lander.key\" }}\n\
             forge = {{ url = \"http://{}/owner/{{repo}}.git\", credential = \"{dir}/lander.auth\" }}\n\
             mirror = {{ url = \"{dir}/second/{{repo}}.git\" }}\n\
             [lander.figures]\nretry_seconds = 1\nrecheck_seconds = 5\n",
            hub.url(),
            forge.at,
        ),
    );
    let mut lander = start(root, "lander", &program("hgl-ai-lander"), &["serve"]);
    let recipe = Sha256::digest(RECIPE);
    let recipe = u64::from_be_bytes(recipe[..8].try_into().unwrap()) >> 1;
    let gate = peers::gate(
        connect("builder").await,
        connect("tester").await,
        tree.clone(),
        recipe,
    );

    let landing = async {
        events
            .until("the adaptor serves", |m| m.env.kind == "evt.forge.issue")
            .await;
        let mut about = About {
            repo: Some("demo".into()),
            issue: Some(1),
            head: Some(head.clone()),
            ..Default::default()
        };
        bridge.publish(peers::ready(&about, BRANCH)).await.unwrap();
        let opened = events
            .until("the pull request is open", |m| {
                m.body["kind"] == "pull-request-opened"
            })
            .await;
        about.pr = opened.env.about.unwrap().pr;
        assert_eq!(about.pr, Some(2));
        // The tier, as the coordinator labels it. The webhook tells the adaptor.
        let tier = json!({"labels": [tier]});
        let path = format!("{repo}/issues/2/labels");
        forge.api("owner", "POST", &path, tier).await;
        let has_tier = |m: &Message| {
            let names = m.body["names"].as_array();
            m.env.kind == "evt.forge.pr" && names.is_some_and(|n| n.contains(&json!("tier-2")))
        };
        events.until("the tier is known", has_tier).await;

        // Evidence counts only once the receiver has named the visit.
        document(&state, "doc.lander.visits.demo", |v| {
            v["seen"]["2"].is_object()
        })
        .await;
        bridge.publish(peers::turn(&about, &main)).await.unwrap();
        bridge.publish(peers::review(&about, &main)).await.unwrap();
        let ask = Draft::new("req.lander.land", json!({})).about(about.clone());
        let coordinator = connect("coordinator").await;
        let until = coordinator.clock().now() + Duration::from_secs(300);
        let Answer::Reply(reply) = coordinator.request(ask, until).await.unwrap() else {
            panic!("the lander gave no answer");
        };
        let (_, reply) = Reply::of(&reply.body).unwrap();
        assert_eq!(reply.state, State::Accepted, "{reply:?}");

        // The lander has read everything and pushes. An event comes first.
        let mut held = pipe::OpenOptions::new()
            .open_receiver(root.join("held"))
            .unwrap();
        let mut said = [0; 5];
        tokio::select! {
            read = held.read_exact(&mut said) => assert_eq!(read.unwrap(), 5),
            m = events.until("never", |_| false) => panic!("{}", m.body),
        }
        let fence = forge_ref(&forge, MARK).expect("the lander's fence passed the receiver");
        let other = About {
            repo: Some("other".into()),
            issue: Some(9),
            head: Some(head.clone()),
            ..Default::default()
        };
        let late = bridge
            .publish(peers::turn(&other, &main))
            .await
            .unwrap()
            .place;
        assert_eq!(forge_ref(&forge, MAIN).as_ref(), Some(&main));
        std::fs::write(root.join("open"), "go\n").unwrap();

        let landed = events
            .until("landed", |m| m.env.kind == "evt.lander.landed")
            .await;
        let merge = landed.body["merge"]["merge_commit"].as_str().unwrap();
        assert_eq!(landed.body["merge"]["previous_main"], *main);
        assert_eq!(landed.env.about.unwrap().pr, about.pr);

        // On the forge: one merge of the judged head onto the judged main.
        assert_eq!(forge_ref(&forge, MAIN).as_deref(), Some(merge));
        let bare = forge.bare();
        let show = |format: &str, name: &str| {
            let git = ["show", "--no-patch", &format!("--format={format}"), name].map(String::from);
            ok(Command::new("git").arg("--git-dir").arg(&bare).args(git))
        };
        assert_eq!(show("%P %T", merge), format!("{main} {head} {tree}"));
        let second = ["--git-dir", "second/demo.git", "rev-parse", MAIN];
        assert_eq!(
            ok(Command::new("git").current_dir(root).args(second)),
            merge
        );

        // Both attempts are counted, the refusal by the place that was late.
        let counted = |v: &Value| v["counted"].as_array().is_some_and(|c| c.len() == 2);
        let dispatch = document(&state, "doc.lander.dispatch.demo", counted).await;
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
        let marks = ok(Command::new("git").arg("--git-dir").arg(&bare).args([
            "log",
            "--format=%B",
            &format!("{fence}..{MARK}"),
        ]));
        let nonce = |n: &Value| n["nonce"].as_str().unwrap().to_owned();
        let stated: Vec<Value> = marks
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let of = |n: &Value| stated.iter().find(|a| a["nonce"] == nonce(n));
        let attempt = of(&taken).expect("the mark of the landing");
        assert_eq!(
            (&attempt["v"], &attempt["land"]["by"]),
            (&json!(1), &json!("rules"))
        );
        assert_eq!(attempt["land"]["head"], *head);
        assert!(of(&refused).is_none(), "{marks}");
    };
    // Only a hang guard: nothing above depends on a time.
    let guard = std::env::var("LANDING_GUARD").map_or(600, |s| s.parse().unwrap());
    tokio::select! {
        () = tokio::time::sleep(Duration::from_secs(guard)) => {
            health(&operator, "lander").await;
            health(&operator, "forge").await;
            eprintln!("--- the mark is at {:?}", forge_ref(&forge, MARK));
            panic!("no landing in {guard} s");
        }
        ended = lander.wait() => panic!("the lander ended: {ended:?}"),
        ended = adaptor.wait() => panic!("the adaptor ended: {ended:?}"),
        ended = server.wait() => panic!("Forgejo ended: {ended:?}"),
        () = gate => panic!("the played builder ended"),
        () = landing => logs.1 = true,
    }
}

/// Where a ref of the forge's repository is.
fn forge_ref(forge: &Forge, name: &str) -> Option<String> {
    let mut git = Command::new("git");
    git.arg("--git-dir").arg(forge.bare());
    let out = git
        .args(["rev-parse", "--verify", "-q", name])
        .output()
        .unwrap();
    let at = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    out.status.success().then_some(at)
}
