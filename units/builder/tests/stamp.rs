#![cfg(feature = "integration")]
//! Deploy verifies a roll by `running_commit` in the started service's `up`
//! (hgl-ai#3467). A real service of this tree is built, packed and started.
//! It needs the checkout, so the release recipe (tests.toml) does not run it.
use futures::StreamExt;
use hgl_ai_builder::{
    lane::Lane,
    service::{Builder, Worker},
};
use hgl_ai_kit::{
    Answer, Clock, Draft, Hub, Reply, Running, State, UtcClock,
    testing::{
        hub_process::OwnedDir,
        layout::{LaidOut, Layout},
        player::{Contracts, Player},
    },
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::Arc,
};
#[path = "support/examples.rs"]
mod examples;

fn git(src: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=Example", "-c", "commit.gpgsign=false"])
        .args(["-c", "user.email=example@example.invalid"])
        .args(args)
        .current_dir(src)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{error}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// The builder reads the fixture cap from the environment, which a test with threads
/// cannot set. So the test runs once more as a child that has it.
fn with_cap(test: &str) -> bool {
    let cap = Path::new("tests/support/cap").canonicalize().unwrap();
    if std::env::var_os("HGL_AI_CAP").is_some_and(|v| v == *cap.as_os_str()) {
        return true;
    }
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("HGL_AI_CAP", cap)
        .status()
        .unwrap();
    assert!(child.success(), "{test}: {child}");
    false
}

/// A builder on one repository, whose checkout is always the one that tree gives.
struct Rig {
    _temp: tempfile::TempDir,
    _examples: examples::Examples,
    root: PathBuf,
    src: PathBuf,
    repo: &'static str,
    unit: &'static str,
    player: Player,
    hub: Arc<dyn Hub>,
    worker: Worker,
    _service: Running,
    asked: u32,
}

impl Rig {
    async fn new(repo: &'static str, unit: &'static str, fill: impl FnOnce(&Path)) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fill(&src);
        git(&src, &["init", "-b", "main"]);
        git(&src, &["add", "."]);
        git(&src, &["commit", "-m", "first"]);
        git(&src, &["remote", "add", "origin", "."]);
        git(&src, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let support = Path::new("tests/support").canonicalize().unwrap();
        let tree = root.join("tree");
        std::os::unix::fs::symlink(support.join("tree"), &tree).unwrap();
        fs::write(root.join("list.json"), "[]").unwrap();
        let examples = examples::Examples::new();
        let roots = examples.roots();
        assert!(examples.manifest().is_file());
        let player = Player::new(&roots).unwrap();
        let hub: Arc<dyn Hub> = player.connect("builder");
        let cfg = serde_json::from_value(json!({"host":"host-a","root":root.join("service"),
            "contracts":roots[0],"tree":tree,"checks":support.join("checks"),
            "toolchain":"example"}))
        .unwrap();
        let worker = Worker::new(Lane::new(cfg).await.unwrap());
        worker.start(hub.clone()).await.unwrap();
        let service = Builder::service(hub.clone())
            .start(Builder::new(
                Contracts::open(&roots).unwrap(),
                worker.clone(),
            ))
            .await
            .unwrap();
        Self {
            _temp: temp,
            _examples: examples,
            root,
            src,
            repo,
            unit,
            player,
            hub,
            worker,
            _service: service,
            asked: 0,
        }
    }

    fn commit(&self, file: &str, text: &str) -> String {
        fs::write(self.src.join(file), text).unwrap();
        git(&self.src, &["add", file]);
        git(&self.src, &["commit", "-m", file]);
        git(&self.src, &["rev-parse", "HEAD"])
    }

    /// Build the head for `purpose`, and give the build's record.
    async fn build(&mut self, purpose: &str, head: &str) -> Value {
        let key = match purpose {
            "gate" => format!("host-a={}=12", self.repo),
            _ => format!("host-a={}", self.repo),
        };
        let answer = |name: &str, body: Value| {
            fs::write(self.root.join(name), body.to_string()).unwrap();
        };
        answer("response.json", json!({"key":key,"dir":self.root}));
        answer("free.json", json!({"key":key,"freed":true}));
        self.asked += 1;
        let n = self.asked;
        let mut body = json!({"id":format!("20261218-1719{n:02}-5d1a08"),"repo":self.repo,
            "head":head,"purpose":purpose,"unit":self.unit,"cold":false,"measurement":false,
            "platform":std::env::consts::OS,"arch":std::env::consts::ARCH});
        let mut env = json!({"id":format!("ask-{n}"),"kind":"req.builder.run","v":2,
            "time":"20261218T164107Z","sender":"operator","reply":format!("_INBOX.operator.{n}")});
        if purpose == "gate" {
            body["base"] = git(&self.src, &["rev-parse", &format!("{head}~")]).into();
            body["issue"] = 12.into();
            env["sender"] = "lander".into();
            env["about"] = json!({"repo":self.repo,"pr":12,"head":head});
        }
        let id = body["id"].clone();
        let asked = json!({"env":env,"body":body});
        let (ask, _) = self.player.give(&asked, false).unwrap();
        self.player
            .hub
            .until(|_| self.player.reply(&ask).is_some())
            .await;
        let (_, reply) = Reply::of(&self.player.reply(&ask).unwrap().body).unwrap();
        assert_ne!(reply.state, State::Refused, "{reply:?}");
        self.player
            .hub
            .until(|h| {
                h.stored().iter().any(|s| {
                    let ended = ["evt.builder.built", "evt.builder.not_run"];
                    ended.contains(&s.subject.as_str()) && s.decode().unwrap().body["id"] == id
                })
            })
            .await;
        self.worker.drained().await;
        let name = format!("doc.builder.build.{}", id.as_str().unwrap());
        let row = self.hub.doc_get(&name).await.unwrap().unwrap().value;
        assert_eq!(row["status"], "pass", "{row}");
        row
    }

    /// The packed program of a build, or of the work that it reused.
    fn program(&self, row: &Value) -> PathBuf {
        let work = row["reused"]["from"].as_str().or(row["id"].as_str());
        let pack = self.root.join("service/artifacts").join(work.unwrap());
        pack.join("pack/bin").join(format!("hgl-ai-{}", self.unit))
    }
}

/// Copy the tracked files of this tree that the service is built from.
fn copy_tree(to: &Path, paths: &[&str]) {
    let from = Path::new("../..").canonicalize().unwrap();
    let mut args = vec!["ls-files", "-z", "--"];
    args.extend(paths);
    for file in git(&from, &args).split('\0').filter(|f| !f.is_empty()) {
        let dest = to.join(file);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(from.join(file), dest).unwrap();
    }
}

struct Program(Child);
impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const COMMENT: &str = "// A change of the unit.\n";

#[tokio::test]
// `usage` has no macOS build (its unit.toml). The builder there also fetches the
// dependencies itself, and a recipe step on macOS has no network (hgl-ai#3562).
#[cfg_attr(target_os = "macos", ignore = "usage is built for Linux only")]
async fn a_packed_service_names_the_version_that_deploy_verifies() {
    if !with_cap("a_packed_service_names_the_version_that_deploy_verifies") {
        return;
    }
    let cargo_home = std::env::var_os("CARGO_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").unwrap()).join(".cargo"),
        PathBuf::from,
    );
    let mut rig = Rig::new("hgl-ai", "usage", |src| {
        copy_tree(src, &["contracts", "kit", "units/usage"]);
        let run = format!(
            "CARGO_HOME='{}' cargo build -j 4 --locked --bins --message-format=json",
            cargo_home.display()
        );
        // The recipe's own value must not reach the program.
        let recipe = format!(
            "repo='hgl-ai'\nunit='usage'\n[[step]]\nname='compile'\nparser='cargo'\n\
             run=\"{run}\"\nenv={{HGL_AI_BUILD_COMMIT='{}'}}\n",
            "f".repeat(40)
        );
        fs::write(src.join("units/usage/recipe.toml"), recipe).unwrap();
    })
    .await;

    let mut landed = Vec::new();
    for _ in 0..2 {
        // The unit's last commit is not the head that landed.
        let main = fs::read_to_string(rig.src.join("units/usage/src/main.rs")).unwrap();
        let version = rig.commit("units/usage/src/main.rs", &(main + COMMENT));
        let gate = rig.build("gate", &version).await;
        git(&rig.src, &["commit", "--allow-empty", "-m", "landed"]);
        let head = git(&rig.src, &["rev-parse", "HEAD"]);
        let artifact = rig.build("artifact", &head).await;
        assert_eq!(artifact["version"], version);
        assert_ne!(version, head);
        // The gate has the same tree and passed, but its program has no stamp.
        assert_eq!(gate["tree"], artifact["tree"]);
        assert!(artifact["reused"].is_null(), "{artifact}");
        // The next build of the landing has the stamped work.
        let again = rig.build("artifact", &head).await;
        assert_eq!(again["reused"]["from"], artifact["id"]);
        assert_eq!(again["version"], version);
        landed.push((version, rig.program(&gate), rig.program(&again)));
    }

    let layout = Layout::read("../../contracts".as_ref()).unwrap();
    let live = LaidOut::start(&layout, &["usage", "deploy"]).await;
    let dir = OwnedDir::new("stamp").unwrap();
    let credential = dir.path().join("key");
    fs::write(&credential, live.credential("usage").render()).unwrap();
    let settings = dir.path().join("settings.toml");
    fs::write(
        &settings,
        format!(
            "[usage.hub]\nurl = {:?}\ncredential = {credential:?}\n",
            live.url()
        ),
    )
    .unwrap();
    let deploy = live.connect("deploy", Arc::new(UtcClock)).await.unwrap();
    let mut ups = deploy
        .consume("deploy", &["evt.usage.up".to_owned()])
        .await
        .unwrap();
    let (first, second) = (&landed[0], &landed[1]);
    // The gate's program is what the artifact must not be. Then the first
    // version runs, the second replaces it, and the first is put back.
    for (program, commit) in [
        (&second.1, None),
        (&first.2, Some(&first.0)),
        (&second.2, Some(&second.0)),
        (&first.2, Some(&first.0)),
    ] {
        let child = Command::new(program)
            .arg("serve")
            .env("HGL_AI_HOST_FILE", &settings)
            .spawn()
            .unwrap();
        let running = Program(child);
        let up = ups.next().await.unwrap().unwrap();
        let body = up.message.as_ref().unwrap().body.clone();
        up.ack().await.unwrap();
        assert_eq!(body["pid"], running.0.id());
        assert_eq!(body["running_commit"].as_str(), commit.map(String::as_str));
        // Deploy then asks this process, by the same identity.
        let until = UtcClock.now() + chrono::Duration::minutes(5);
        let asked = Draft::new("req.usage.health", json!({}));
        let Answer::Reply(asked) = deploy.request(asked, until).await.unwrap() else {
            panic!("no answer to the health request");
        };
        let (_, reply) = Reply::of(&asked.body).unwrap();
        let health = reply.value.unwrap();
        assert_eq!(health["id"], body["id"]);
        assert_eq!(health["running_commit"], body["running_commit"]);
    }
}

/// Deploy rolls hgl-ai alone. The work of another repository's gate still
/// answers for its artifact, which can be hours of compiling.
#[tokio::test]
async fn the_gate_of_another_repository_still_answers_for_its_artifact() {
    if !with_cap("the_gate_of_another_repository_still_answers_for_its_artifact") {
        return;
    }
    let mut rig = Rig::new("demo", "demo", |src| {
        let unit = src.join("units/demo");
        fs::create_dir_all(&unit).unwrap();
        fs::write(unit.join("unit.toml"), "name='demo'\n").unwrap();
        fs::write(unit.join("tests.toml"), "").unwrap();
        let recipe = "repo='demo'\nunit='demo'\n[[step]]\nname='compile'\n\
                      run='test -z \"${HGL_AI_BUILD_COMMIT+set}\"'\n";
        fs::write(unit.join("recipe.toml"), recipe).unwrap();
    })
    .await;
    let head = rig.commit("units/demo/change", "a");
    let gate = rig.build("gate", &head).await;
    let artifact = rig.build("artifact", &head).await;
    assert_eq!(artifact["reused"]["from"], gate["id"]);
}
