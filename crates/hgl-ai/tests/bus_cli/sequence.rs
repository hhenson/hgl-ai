use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::{Arc, Mutex};

use hgl_ai_proto::{Kind, Note, STREAM_NOTES, TaskKey, TreeRecord};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Barrier;

use super::*;

const HEAD: &str = "1111111111111111111111111111111111111111";
const REVIEWED: &str = "2222222222222222222222222222222222222222";
const NEXT: &str = "3333333333333333333333333333333333333333";
const MERGE: &str = "4444444444444444444444444444444444444444";
const NEXT_MERGE: &str = "5555555555555555555555555555555555555555";

#[derive(Default)]
struct Fixture {
    pulls: Mutex<BTreeMap<u64, Value>>,
    parent: Mutex<Value>,
    race: Mutex<Option<Arc<Barrier>>>,
}

impl Fixture {
    fn pull(&self, pr: u64, head: &str, merge: Option<&str>) {
        self.pulls.lock().unwrap().insert(pr, json!({
            "number": pr, "state": if merge.is_some() { "closed" } else { "open" },
            "merged": merge.is_some(), "merge_commit_sha": merge, "draft": false, "mergeable": true,
            "head": {"ref":format!("codex/q7-item-{pr}"), "sha":head, "repo":{"full_name":"example/alpha"}},
            "base": {"ref":"trunk", "repo":{"full_name":"example/alpha"}}
        }));
    }
}

async fn serve(fixture: Arc<Fixture>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let fixture = fixture.clone();
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                let path = line.split_whitespace().nth(1).unwrap();
                let value = if path == "/api/v1/repos/example/alpha/issues/7" {
                    let barrier = fixture.race.lock().unwrap().clone();
                    if let Some(barrier) = barrier {
                        tokio::time::timeout(Duration::from_secs(30), barrier.wait())
                            .await
                            .unwrap();
                    }
                    Some(fixture.parent.lock().unwrap().clone())
                } else {
                    path.strip_prefix("/api/v1/repos/example/alpha/pulls/")
                        .and_then(|n| n.parse().ok())
                        .and_then(|n| fixture.pulls.lock().unwrap().get(&n).cloned())
                };
                let status = if value.is_some() {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let body = value.unwrap_or(Value::Null).to_string();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            });
        }
    });
    url
}

fn configure_forge(hub: &Hub, url: &str) {
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.repos = vec!["alpha".into()];
    cfg.github.branch_prefix = "codex/".into();
    cfg.github.owner = "example".into();
    cfg.github.clone_url = format!("{url}/{{owner}}/{{repo}}.git");
    cfg.github.web_url = url.into();
    cfg.forge = Some(
        toml::from_str(&format!(
            r#"
default_profile = "local"
[profiles.local]
provider = "forgejo"
owner = "example"
web_base = "{url}"
api_base = "{url}/api/v1"
clone_url = "{url}/{{owner}}/{{repo}}.git"
"#
        ))
        .unwrap(),
    );
    cfg.forge_install = Some(
        toml::from_str(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
profile = "local"
main_branch = "trunk"
binary = "/example/forgejo"
"#,
        )
        .unwrap(),
    );
    let token = hub.dir.0.join("forge.token");
    std::fs::write(&token, "fixture").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    cfg.github
        .profile_tokens
        .insert("local".into(), token.display().to_string());
    cfg.save(&hub.config).unwrap();
}

async fn run(hub: &Hub, cred: &Path, args: &[&str]) -> Output {
    tokio::process::Command::from(hub.cmd(args))
        .env("HGL_AI_HUB_CREDENTIAL", cred)
        .output()
        .await
        .unwrap()
}

fn revision(output: &Output) -> String {
    serde_json::from_str::<Value>(&ok(output)).unwrap()["revision"]
        .as_u64()
        .unwrap()
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sequence_edits_and_observation_on_live_jetstream() {
    for accounts in [false, true] {
        let mut registry = Registry::default();
        let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
        let controller = registry
            .issue("test-controller", HubRole::Controller, false)
            .unwrap();
        let console = registry
            .issue("test-console", HubRole::Console, false)
            .unwrap();
        let seat = registry.issue("test-seat", HubRole::Seat, false).unwrap();
        let auth = if accounts {
            Auth::Accounts(&registry)
        } else {
            Auth::Users(&registry)
        };
        let hub = Hub::start_conf("sequence", &seat, |dir| {
            let store = dir.join("store");
            std::fs::create_dir_all(&store).unwrap();
            render_conf("127.0.0.1", 0, &store, &auth)
        })
        .unwrap();
        let write = |name, contents: &str| {
            let file = hub.dir.0.join(name);
            std::fs::write(&file, contents).unwrap();
            file
        };
        let admin_cred = write("admin.cred", &admin);
        let controller_cred = write("controller.cred", &controller);
        let console_cred = write("console.cred", &console);
        let seat_cred = write("seat.cred", &seat);
        let Some(Credential::Nkey { seed, .. }) = parse_credential(&seat).unwrap() else {
            panic!("expected an NKey")
        };
        let forged = write(
            "forged.cred",
            &Credential::render_nkey("test-seat", "controller", &seed),
        );
        ok(&run(&hub, &admin_cred, &["init"]).await);
        let bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
            .await
            .unwrap();
        let task = TaskKey {
            repo: "alpha".into(),
            issue: 7,
        };
        let tree: TreeRecord = serde_json::from_value(json!({
            "host": "test-host", "seat": "w1", "task": task, "path": "fixture",
            "branch": "codex/q7-item-42", "created_at": "20261207T175939Z"
        }))
        .unwrap();
        let fixture = Arc::new(Fixture::default());
        *fixture.parent.lock().unwrap() = json!({"number":7,"state":"open","labels":[]});
        fixture.pull(41, HEAD, None);
        fixture.pull(42, NEXT, None);
        configure_forge(&hub, &serve(fixture.clone()).await);

        let item = |id| json!({"id":id,"instructions":format!("Implement {id}")});
        let plan = |seat, items| {
            json!({
            "seat": seat, "priority": {"level":"owner-priority","source":"owner request #7"}, "items": items
        }).to_string()
        };
        let normal = write(
            "plan.json",
            &plan("w1", vec![item("A"), item("B"), item("C")]),
        );
        let shorter = write("short.json", &plan("w1", vec![item("A"), item("B")]));
        let dup = write("duplicate.json", &plan("w1", vec![item("A"), item("A")]));
        let wrong = write("wrong.json", &plan("w2", vec![item("A")]));
        let rewind = write("rewind.json", &plan("w1", vec![item("B"), item("A")]));
        let register = |file: &Path, rev: &str| {
            [
                "--json".to_string(),
                "sequence".into(),
                "register".into(),
                "alpha".into(),
                "7".into(),
                "--plan".into(),
                file.display().to_string(),
                "--if-revision".into(),
                rev.to_owned(),
            ]
        };
        let register_run = |cred, file: &Path, rev: &str| {
            let args = register(file, rev);
            let hub = &hub;
            async move { run(hub, cred, &args.each_ref().map(String::as_str)).await }
        };
        let report = || async {
            let output = run(
                &hub,
                &seat_cred,
                &["--json", "sequence", "status", "alpha", "7"],
            )
            .await;
            serde_json::from_str::<Value>(&ok(&output)).unwrap()
        };
        let bind = |item: &str, pr: &str, head: &str, rev: &str| {
            let args = [
                "--json",
                "sequence",
                "bind",
                "alpha",
                "7",
                item,
                pr,
                head,
                "--if-revision",
                rev,
            ]
            .map(str::to_string);
            let (hub, cred) = (&hub, &controller_cred);
            async move { run(hub, cred, &args.each_ref().map(String::as_str)).await }
        };
        let failure = |out: Output, message: &str| {
            assert!(
                !out.status.success() && String::from_utf8_lossy(&out.stderr).contains(message),
                "{out:?}"
            );
        };

        assert!(report().await.is_null());
        failure(
            register_run(&controller_cred, &normal, "0").await,
            "current implementor tree",
        );
        bus.tree_put(&tree).await.unwrap();
        failure(
            register_run(&seat_cred, &normal, "0").await,
            "controller or console",
        );
        failure(
            register_run(&forged, &normal, "0").await,
            "may not publish there",
        );
        failure(
            run(
                &hub,
                &seat_cred,
                &["state", "put", &hgl_ai_gh::sequence::key(&task), "{}"],
            )
            .await,
            "may not publish there",
        );
        failure(
            register_run(&controller_cred, &wrong, "0").await,
            "current implementor tree",
        );
        failure(
            register_run(&controller_cred, &dup, "0").await,
            "duplicate sequence item ID",
        );
        *fixture.parent.lock().unwrap() = json!({"number":7,"state":"closed","labels":[]});
        failure(
            register_run(&controller_cred, &normal, "0").await,
            "open parent issue",
        );
        *fixture.parent.lock().unwrap() = json!({"number":7,"state":"open","labels":[]});

        // Both writers read revision zero before the Forge issue reply lets them proceed.
        *fixture.race.lock().unwrap() = Some(Arc::new(Barrier::new(2)));
        let (left, right) = tokio::join!(
            register_run(&controller_cred, &normal, "0"),
            register_run(&console_cred, &normal, "0")
        );
        *fixture.race.lock().unwrap() = None;
        let (winner, loser) = if left.status.success() {
            (left, right)
        } else {
            (right, left)
        };
        let rev = revision(&winner);
        assert_eq!(loser.status.code(), Some(3), "{loser:?}");
        assert_eq!(report().await["phase"], "unbound");
        failure(
            bind("B", "42", NEXT, &rev).await,
            "bind the current item first",
        );
        let rev = revision(&bind("A", "41", HEAD, &rev).await);
        failure(bind("C", "42", NEXT, &rev).await, "immediate successor");
        failure(
            bind("B", "42", NEXT, &rev).await,
            "waiting for landing confirmation",
        );
        failure(bind("A", "42", NEXT, &rev).await, "cannot be replaced");

        let mut ask = Note::new(
            Seat::new("controller").unwrap(),
            Seat::new("operator").unwrap(),
            Kind::Note,
            format!("Land: alpha#41 head {HEAD}"),
        );
        ask.repo = Some("alpha".into());
        ask.issue = 41;
        ask.head = Some(HEAD.into());
        bus.send(&ask).await.unwrap();
        let js = nats_for(&hub, &admin).await;
        let notes = || async {
            js.get_stream(STREAM_NOTES)
                .await
                .unwrap()
                .cached_info()
                .state
                .messages
        };
        assert_eq!(notes().await, 1);
        let open = report().await;
        assert_eq!(open["phase"], "waiting");
        assert_eq!(report().await, open);
        assert_eq!(notes().await, 1);

        fixture.pull(41, REVIEWED, None);
        assert_eq!(report().await["phase"], "waiting_for_confirmation");
        let rev = revision(&bind("A", "41", REVIEWED, &rev).await);
        let rev = revision(&register_run(&console_cred, &shorter, &rev).await);
        fixture.pull(41, REVIEWED, Some(MERGE));
        assert_eq!(report().await["phase"], "waiting_for_confirmation");
        bus.append_line("landed.log", &format!("20261207T175939Z alpha #41 {MERGE}"))
            .await
            .unwrap();
        let due = report().await;
        assert_eq!(due["phase"], "due");
        assert_eq!(due["current"]["id"], "A");
        assert_eq!(due["next_due"]["id"], "B");
        assert_eq!(due["evidence"]["merge"], MERGE);
        // Each CLI invocation starts a fresh process with no observation cache.
        assert_eq!(report().await, due);
        *fixture.parent.lock().unwrap() = json!({"number":7,"state":"closed","labels":[]});
        let closed = report().await;
        assert_eq!(closed["phase"], "parent_closed");
        assert!(closed["next_due"].is_null());
        *fixture.parent.lock().unwrap() = json!({"number":7,"state":"open","labels":[]});
        failure(
            bind("B", "41", REVIEWED, &rev).await,
            "cannot move to another item",
        );
        let rev = revision(&bind("B", "42", NEXT, &rev).await);
        let adopted = report().await;
        assert_eq!(adopted["phase"], "waiting");
        assert_eq!(adopted["current"]["id"], "B");
        failure(bind("A", "41", REVIEWED, &rev).await, "immediate successor");
        failure(
            register_run(&controller_cred, &rewind, &rev).await,
            "cannot change or reorder",
        );
        fixture.pull(42, NEXT, Some(NEXT_MERGE));
        bus.state_put(
            "landed.log",
            &format!("20261207T180000Z alpha #42 {NEXT_MERGE}\n"),
        )
        .await
        .unwrap();
        let complete = report().await;
        assert_eq!(complete["phase"], "complete");
        assert!(complete["next_due"].is_null());
        assert_eq!(report().await, complete);
        assert_eq!(notes().await, 1);
    }
}
