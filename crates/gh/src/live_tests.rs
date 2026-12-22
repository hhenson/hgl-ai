//! Live tests against a real `nats-server -js` on an ephemeral loopback port with a
//! temporary store and a scripted forge. Runs in the `integration-tests` tier and fails
//! when `nats-server` is not on `PATH`.

use std::process::Command;
use std::time::{Duration, Instant};

use hgl_ai_bus::{Bus, ProvisionOptions};
use hgl_ai_proto::{Kind, Note, Seat};
use hgl_ai_test_hub::{HubOptions, TestHub};

use crate::backlog::Backlog;
use crate::coord::{self, CoordOpts};
use crate::exec::fake::FakeGh;
use crate::lock::LandLock;
use crate::table::Table;
use crate::testutil::{empty_intake, fixture, intake_node, settings, without_receipts};
use crate::{Error, land, state, store};

pub(crate) struct Hub {
    inner: TestHub,
    _dir: Option<tempfile::TempDir>,
    pub(crate) url: String,
    /// The port of a killed hub, held so no other hub started by a parallel test can take
    /// it: the client reconnects to whatever listens there, and a different server id
    /// makes the outcome depend on the other test's timing (hgl-ai#1257, hgl-ai#196).
    dead_port: Option<std::net::TcpListener>,
}

impl Hub {
    /// Stop the server for good and keep its port silent: connections wait in the
    /// backlog and are never answered, as a hub that is down.
    fn kill(&mut self) {
        self.inner.stop();
        self.dead_port = Some(
            std::net::TcpListener::bind(("127.0.0.1", self.inner.port()))
                .expect("the killed hub's port is still free to hold"),
        );
    }
}

pub(crate) fn hub() -> Option<Hub> {
    let inner = HubOptions::flags()
        .require(cfg!(feature = "integration-tests"))
        .try_start()?;
    let url = inner.url().to_string();
    Some(Hub {
        inner,
        _dir: None,
        url,
        dead_port: None,
    })
}

pub(crate) fn hub_with_auth(auth: &hgl_ai_install::nats::Auth<'_>) -> Option<Hub> {
    use hgl_ai_install::nats::render_conf;
    hgl_ai_test_hub::nats_server(cfg!(feature = "integration-tests"))?;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("store")).unwrap();
    let conf = render_conf("127.0.0.1", 0, &dir.path().join("store"), auth);
    let inner = HubOptions::conf(conf)
        .dir(dir.path())
        .require(cfg!(feature = "integration-tests"))
        .try_start()?;
    let url = inner.url().to_string();
    Some(Hub {
        inner,
        _dir: Some(dir),
        url,
        dead_port: None,
    })
}

impl Hub {
    /// Stop the server, remove its store, and start another on the same port: a fresh store
    /// at the same endpoint, which a connected client reconnects to.
    fn restart_fresh(&mut self) {
        self.inner.stop();
        std::fs::remove_dir_all(self.inner.dir().join("store")).unwrap();
        self.inner.start_same_port();
        assert_eq!(self.inner.url(), self.url);
    }
}

pub(super) async fn bus(h: &Hub) -> Bus {
    let b = Bus::connect_url(&h.url, None).await.unwrap();
    b.provision().await.unwrap();
    b
}

pub(crate) async fn review_hub() -> (Hub, Bus) {
    use hgl_ai_install::{
        nats::Auth,
        users::{Registry, Role},
    };
    let mut users = Registry::default();
    let admin = users.issue("admin", Role::Admin, false).unwrap();
    let h = hub_with_auth(&Auth::Users(&users)).unwrap();
    let b = Bus::connect_with(&h.url, hgl_ai_bus::parse_credential(&admin).unwrap())
        .await
        .unwrap();
    b.provision().await.unwrap();
    (h, b)
}

// Single-signing-connection fixtures model one authorized shared bridge.
pub(crate) fn authorize_review_hub(h: &Hub, b: &Bus, s: &mut crate::Settings) {
    let mut users = hgl_ai_install::users::Registry::default();
    users
        .register(
            "review",
            hgl_ai_install::users::Role::Seat,
            &b.nkey_public().unwrap(),
            false,
        )
        .unwrap();
    users
        .issue("coord", hgl_ai_install::users::Role::Coord, false)
        .unwrap();
    review_registry(
        h,
        &users,
        s,
        &[
            "w1",
            "w2",
            "w3",
            "w4",
            "r1",
            "r2",
            "r4",
            "r5",
            "r6",
            "r7",
            "r8",
            s.controller.clone().as_str(),
        ],
    );
}

pub(crate) fn revoke_publisher(h: &Hub, name: &str) {
    let path = hgl_ai_install::users::registry_path(h.inner.dir());
    let mut users: hgl_ai_install::users::Registry =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(users.get(name).is_some());
    users.users.retain(|u| u.name != name);
    std::fs::write(path, toml::to_string(&users).unwrap()).unwrap();
}

pub(crate) fn review_registry(
    h: &Hub,
    users: &hgl_ai_install::users::Registry,
    s: &mut crate::Settings,
    seats: &[&str],
) {
    review_registry_as(h, users, s, seats, None);
}

/// [`review_registry`] with `fleet.review_controller_user`.
pub(crate) fn review_registry_as(
    h: &Hub,
    users: &hgl_ai_install::users::Registry,
    s: &mut crate::Settings,
    seats: &[&str],
    controller_user: Option<&str>,
) {
    let mut cfg = hgl_ai_config::Config::new("hub");
    cfg.server = Some(Default::default());
    cfg.fleet.review_coordinator_user = Some("coord".into());
    cfg.fleet.review_controller_user = controller_user.map(Into::into);
    cfg.paths.data_dir = h.inner.dir().display().to_string();
    cfg.fleet.bridge_hosts.insert(
        "review".into(),
        seats.iter().map(|name| Seat::new(*name).unwrap()).collect(),
    );
    std::fs::write(
        hgl_ai_install::users::registry_path(h.inner.dir()),
        toml::to_string(users).unwrap(),
    )
    .unwrap();
    s.review_publishers = crate::Settings::from_config(&cfg)
        .unwrap()
        .review_publishers;
}

pub(crate) async fn assign_review(b: &Bus, s: &crate::Settings, receipt: &mut Note) {
    let mut request = Note::new(
        s.controller.clone(),
        receipt.sender.clone(),
        Kind::Review,
        "Review",
    );
    request.repo.clone_from(&receipt.repo);
    request.issue = receipt.issue;
    request.head.clone_from(&receipt.head);
    crate::routing::stamp_review(b, s, &mut request)
        .await
        .unwrap();
    let seq = b.send(&request).await.unwrap().seq;
    if receipt.receipt_identity.is_some() {
        receipt.receipt_checkout = Some(Box::new(hgl_ai_proto::ReviewCheckout {
            owner_approval: None,
            stream: Some(b.notes_tail().await.unwrap().0),
            request: seq,
            base: "origin/main".into(),
            main: crate::state::parse_receipt(&receipt.body).unwrap().main,
        }));
    }
}

/// Ordinary test hubs have no configured sender keys. Advertise the live
/// identities used by the receipt checks there.
pub(super) async fn review_host(bus: &Bus, seats: &[(&str, &str, &str, &str)]) {
    let seats: Vec<_> = seats.iter().map(|(seat, role, family, model)| {
        serde_json::json!({"seat":seat,"role":role,"family":family,"model":model,"runtime":"codex"})
    }).collect();
    bus.host_put(
        &serde_json::from_value(serde_json::json!({
            "host":"review","updated_at":hgl_ai_proto::utc_now_stamp(),"memcap_gb":64,
            "work_root_free_gb":100,"seats":seats
        }))
        .unwrap(),
    )
    .await
    .unwrap();
}

const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";

/// Add complete, empty label and linked-issue replies to older train scripts.
fn auto_land_fixture(gh: FakeGh, full: &str, main: &str) -> FakeGh {
    use crate::exec::Output;
    use serde_json::json;
    {
        let mut rules = gh.rules.lock().unwrap();
        for (_, output, _) in rules.iter_mut() {
            if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&output.stdout)
                && value.get("state").is_some()
                && value.get("head").is_some()
                && value.get("base").is_some()
            {
                value["base"]["sha"] = json!(main);
                value["base"]["repo"] = json!({"full_name":full});
                if value["head"].get("repo").is_none() {
                    value["head"]["repo"] = json!({"full_name":full});
                }
                value["changed_files"] = json!(1);
                value["labels"] = json!([]);
                output.stdout = value.to_string();
            }
        }
        rules.insert(0, ("closingIssuesReferences".into(), Output { ok: true, stdout: r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}}"#.into(), stderr: String::new() }, false));
        for suffix in ["labels", "events"] {
            let endpoint = format!("issues/980/{suffix}");
            if !rules
                .iter()
                .any(|(pattern, _, _)| pattern.contains(&endpoint))
            {
                rules.insert(
                    0,
                    (
                        format!("{endpoint}?per_page=100"),
                        Output {
                            ok: true,
                            stdout: "[]".into(),
                            stderr: String::new(),
                        },
                        false,
                    ),
                );
            }
        }
    }
    let mut gh = gh;
    for pr in [1, 2, 3, 7, 8, 9, 10, 980] {
        gh = gh
            .on(&format!("issues/{pr}/labels?per_page=100"), "[]")
            .on(&format!("issues/{pr}/events?per_page=100"), "[]");
    }
    gh.on("issues/980", &json!({"number":980,"state":"open","labels":[],"repository_url":format!("https://api.github.com/repos/{full}")}).to_string())
}

fn locked(r: Result<LandLock, Error>) -> String {
    match r {
        Err(Error::Locked(m)) => m,
        Err(e) => panic!("not Locked: {e}"),
        Ok(l) => panic!("acquired {}", l.name()),
    }
}

/// `merge-async`'s answer for a merge done at once.
const MERGED_ASYNC: &str = "{\"status\":\"merged\",\"details\":{\"message\":\"merged\"}}";

/// A scripted GitHub under which the gate merges `alpha#7` at `HEAD`.
fn mergeable() -> FakeGh {
    FakeGh::default()
        .on("issues/980", r#"{"number":980,"state":"open","labels":[],"repository_url":"https://api.github.com/repos/hhenson/alpha"}"#)
        .approved_landing(
            "hhenson/alpha",
            HEAD,
            "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
            &fixture("pr-open.json"),
        )
        .on("pulls/7/merge-async", MERGED_ASYNC)
        .on("pulls/7/files", &fixture("pr-files.json"))
        .on(
            "Accept: application/vnd.github.v3.diff",
            &fixture("pr.diff"),
        )
        .on("pulls/7", &fixture("pr-open.json"))
        .on("issues/7/comments", &fixture("comments-clean.json"))
        .on("compare/", "{\"ahead_by\":0,\"files\":[]}")
        .on("check-runs", "{\"total_count\":0,\"check_runs\":[]}")
        .on("/status?per_page", "{\"total_count\":0,\"statuses\":[]}")
        .on(
            "git/ref/heads/main",
            "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}",
        )
        .on(
            "graphql",
            "{\"data\":{\"repository\":{\"pullRequest\":{\"reviewThreads\":{\"pageInfo\":{\"hasNextPage\":false},\"nodes\":[]}}}}}",
        )
}

/// A JetStream API request over the plain NATS protocol (the hub here has no auth), for a
/// test to change the hub under the code it tests. Returns the reply's payload.
fn js_api(url: &str, subject: &str, payload: &str) -> String {
    use std::io::{BufRead, BufReader, Write};
    let addr = url.trim_start_matches("nats://");
    let stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut w = stream.try_clone().unwrap();
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    assert!(line.starts_with("INFO"), "{line}");
    write!(
        w,
        "CONNECT {{\"verbose\":false,\"pedantic\":false}}\r\nSUB _INBOX.t 1\r\nPUB {subject} _INBOX.t {}\r\n{payload}\r\nPING\r\n",
        payload.len()
    )
    .unwrap();
    loop {
        line.clear();
        r.read_line(&mut line).unwrap();
        if line.starts_with("MSG _INBOX.t") {
            line.clear();
            r.read_line(&mut line).unwrap();
            return line.trim().to_string();
        }
        assert!(!line.starts_with("-ERR"), "{line}");
    }
}

/// A scripted GitHub that runs `then` once, right before the first call whose arguments
/// contain `pattern`: a write another process makes while a request is in flight.
struct Before {
    gh: FakeGh,
    pattern: &'static str,
    then: std::sync::Mutex<Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>>,
}

impl Before {
    fn new(
        gh: FakeGh,
        pattern: &'static str,
        then: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Before {
        Before {
            gh,
            pattern,
            then: std::sync::Mutex::new(Some(Box::pin(then))),
        }
    }
}

impl crate::exec::Gh for Before {
    crate::exec::fake::scripted_landing!();
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        if args.join(" ").contains(self.pattern) {
            let then = self.then.lock().unwrap().take();
            if let Some(then) = then {
                then.await;
            }
        }
        self.gh.exec(args, stdin).await
    }
}

const MERGE: &str = "01e99ea5e46457bac035ca8a2699b6b6575b32ed";
const TEST_MERGE: &str = "5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e";

async fn register_pr_author(b: &Bus, repo: &str) {
    register_author(b, repo, hgl_ai_proto::Family::Kimi).await;
}

async fn register_author(b: &Bus, repo: &str, family: hgl_ai_proto::Family) {
    let tree = hgl_ai_proto::TreeRecord {
        host: "build-1".into(),
        seat: Seat::new("w1").unwrap(),
        task: hgl_ai_proto::TaskKey {
            repo: repo.into(),
            issue: 980,
        },
        review: false,
        path: format!("/w/w1/{repo}-980"),
        branch: Some("codex/980-format-patterns".into()),
        created_at: "20260101T000000Z".into(),
        size_bytes: 0,
        families: vec![family],
        class: None,
        class_seq: None,
        class_stream: None,
        created_stream: None,
        seq: None,
        notes_stream: None,
        handoff_seq: None,
        assign_seq: None,
        assign_done_stream: None,
        assign_done_seq: None,
        sequence_start: None,
    };
    b.tree_put(&tree).await.unwrap();
}

/// The hub as a landing of `alpha#7` (issue 980) finds it: the author's tree with its
/// family, and a clean review receipt from another family among the controller's notes
/// (with notes that are not one for it around it).
async fn authored_and_reviewed(b: &Bus) {
    reviewed(b, true, hgl_ai_proto::Family::Kimi).await;
}

async fn reviewed(b: &Bus, bind_pr: bool, family: hgl_ai_proto::Family) {
    register_author(b, "alpha", family).await;
    if bind_pr {
        crate::authors::record(b, "alpha", 980, [980], [family])
            .await
            .unwrap();
        crate::authors::record(b, "alpha", 7, [980], [family])
            .await
            .unwrap();
    }
    let controller = Seat::new("controller").unwrap();
    let note = |kind: Kind, from: &str, pr: u64, body: &str| {
        let mut n =
            hgl_ai_proto::Note::new(Seat::new(from).unwrap(), controller.clone(), kind, body);
        n.repo = Some("alpha".into());
        n.issue = pr;
        if kind.needs_head() {
            n.head = Some(HEAD.into());
        }
        n
    };
    let r = fixture("receipt.json");
    for n in [
        note(
            Kind::Receipt,
            "desk",
            7,
            "[desk] Sets: alpha#7 at 1f461fa7 on main 0a0a0a0a, exit 0: x",
        ),
        note(Kind::Receipt, "r1", 8, &r.replace("\"pr\": 7", "\"pr\": 8")),
        note(Kind::Ready, "w1", 7, "[codex] Ready: alpha#7"),
        note(
            Kind::Receipt,
            "r1",
            7,
            &format!("[claude] Receipt:\n```json\n{r}```\n"),
        ),
    ] {
        b.send(&n).await.unwrap();
    }
    let seen = crate::gate::receipts(b, &settings(), "alpha", 7)
        .await
        .unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].sender, "r1");
}

/// The pull request read open `open` times, then merged. `land` reads it twice before its
/// first merge request: the entry read, then the entry read again after the table.
fn entry_reads_gh(open: usize, after: impl FnOnce(FakeGh) -> FakeGh) -> FakeGh {
    let main = "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}";
    let mut gh = FakeGh::default()
        .on("issues/980", r#"{"number":980,"state":"open","labels":[],"repository_url":"https://api.github.com/repos/hhenson/alpha"}"#)
        .approved_landing(
            "hhenson/alpha",
            HEAD,
            "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
            &fixture("pr-open.json"),
        )
        .on("pulls/7/merge-async", MERGED_ASYNC)
        .on("pulls/7/files", &fixture("pr-files.json"))
        .on(
            "Accept: application/vnd.github.v3.diff",
            &fixture("pr.diff"),
        )
        .on("issues/7/comments", &fixture("comments-clean.json"))
        .on("compare/", "{\"ahead_by\":0,\"files\":[]}")
        .on("check-runs", "{\"total_count\":0,\"check_runs\":[]}")
        .on("/status?per_page", "{\"total_count\":0,\"statuses\":[]}")
        .on(
            "graphql",
            "{\"data\":{\"repository\":{\"pullRequest\":{\"reviewThreads\":{\"pageInfo\":{\"hasNextPage\":false},\"nodes\":[]}}}}}",
        );
    for _ in 0..open {
        gh = gh.once("pulls/7", &fixture("pr-open.json"));
    }
    after(gh)
        .once("git/ref/heads/main", main)
        .on("pulls/7", &fixture("pr-merged.json"))
        .on("git/ref/heads/main", main)
}

/// Everything the gate and the steps after the merge read, for `alpha#7` at `HEAD`; the
/// pull request reads `open` once (the gate), then `merged`. `after` goes first, so it can
/// fail a call once.
fn landing_gh(after: impl FnOnce(FakeGh) -> FakeGh) -> FakeGh {
    entry_reads_gh(2, after)
}

async fn landed_notes(b: &Bus) -> Vec<(String, u64)> {
    let all = b
        .read_notes(
            &[Seat::new("w1").unwrap(), Seat::broadcast()],
            1,
            100,
            Duration::ZERO,
        )
        .await
        .unwrap();
    all.into_iter()
        .filter(|n| n.note.kind == Kind::Landed)
        .map(|n| (n.note.recipient.to_string(), n.note.issue))
        .collect()
}

fn posts(gh: &FakeGh, what: &str) -> usize {
    gh.calls()
        .iter()
        .filter(|c| c.contains(what) && (c.contains("-X POST") || c.contains("-X PUT")))
        .count()
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// A commit on branch `branch` of the seed from `from`, writing `file`, pushed.
fn commit_on(seed: &std::path::Path, branch: &str, from: &str, file: &str, text: &str) -> String {
    git(seed, &["checkout", "--quiet", "-B", branch, from]);
    std::fs::write(seed.join(file), text).unwrap();
    git(seed, &["add", file]);
    git(
        seed,
        &["commit", "--quiet", "-m", &format!("{branch} {file}")],
    );
    git(seed, &["push", "--quiet", "--force", "origin", branch]);
    git(seed, &["rev-parse", "HEAD"])
}

/// Ask until the verdict is judged (pass, fail) or the gate build did not run.
async fn judged(
    b: &Bus,
    builds: &crate::builds::GateBuilds,
    name: &str,
    head: &str,
    main: &str,
) -> crate::builds::VerdictState {
    use crate::builds::{VerdictState, verdict_state};
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let st = verdict_state(Some(b), Some(builds), "demo", 7, name, head, main)
            .await
            .unwrap();
        match st {
            VerdictState::Building(_) => {}
            VerdictState::Missing(ref why) => panic!("nothing asked: {why:?}"),
            other => return other,
        }
        assert!(Instant::now() < deadline, "no verdict for {name}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A hub, an origin with `main` at m1 and a pull request head off it, the recipe, and a
/// local builder `lab1` (unless `builder` is false).
struct GateRig {
    h: Hub,
    b: Bus,
    _tmp: tempfile::TempDir,
    seed: std::path::PathBuf,
    m1: String,
    head: String,
    name: &'static str,
    stop: Option<tokio::sync::watch::Sender<bool>>,
    svc: Option<
        tokio::task::JoinHandle<std::result::Result<(), hgl_ai_build::service::ServiceError>>,
    >,
}

const GATE_RECIPE: &str = "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"test -f g.txt -o -f bad.txt && test ! -f bad.txt\"\nmemcap_gb = 1\ntime = \"2m\"\n";

impl GateRig {
    async fn start(builder: bool) -> Option<GateRig> {
        Self::start_with_slots(u32::from(builder)).await
    }
    async fn start_with_slots(slots: u32) -> Option<GateRig> {
        let h = hub()?;
        let b = bus(&h).await;
        let builder_bus = if slots > 0 {
            Some(Bus::connect_url(&h.url, None).await.unwrap())
        } else {
            None
        };
        Some(Self::with_hub(h, b, builder_bus, slots).await)
    }

    async fn with_hub(h: Hub, b: Bus, builder_bus: Option<Bus>, slots: u32) -> GateRig {
        use hgl_ai_build::service::{self, Settings};
        use std::sync::Arc;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let bare = root.join("origin.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
        git(&root, &["clone", "--quiet", bare.to_str().unwrap(), "seed"]);
        let seed = root.join("seed");
        git(&seed, &["checkout", "--quiet", "-b", "main"]);
        std::fs::write(seed.join("f.txt"), "one\n").unwrap();
        git(&seed, &["add", "f.txt"]);
        git(&seed, &["commit", "--quiet", "-m", "c0"]);
        git(&seed, &["push", "--quiet", "origin", "main"]);
        let m1 = git(&seed, &["rev-parse", "HEAD"]);
        let head = commit_on(&seed, "feature", &m1, "g.txt", "g\n");
        hgl_ai_build::store::recipe_put(&b, GATE_RECIPE, None)
            .await
            .unwrap();
        let platform = hgl_ai_proto::build::Platform::current().unwrap();
        let (mut stop, mut svc) = (None, None);
        if let Some(builder_bus) = builder_bus {
            let mut cfg = hgl_ai_config::Config::new("lab1");
            cfg.paths.work_root = root.join("work").display().to_string();
            cfg.paths.data_dir = root.join("data").display().to_string();
            cfg.builder.concurrency = slots;
            // The rig builds no Rust: a macOS session lane seeds no toolchain (hgl-ai#778).
            cfg.builder.rust = false;
            let lanes = service::lanes(&cfg, std::path::PathBuf::from("ssh")).unwrap();
            let origin = bare.display().to_string();
            let settings = Settings {
                author: hgl_ai_config::install::InstallProfile::legacy()
                    .builder_git
                    .clone(),
                clone_url: Arc::new(move |_| origin.clone()),
                toolchains: vec!["git".into()],
                heartbeat: service::HEARTBEAT,
                verdict_write_denial: None,
                pr_ended: None,
                wait_for_outgoing: false,
                handover_timeout: None,
            };
            let svc_bus = Arc::new(builder_bus);
            let (tx, rx) = tokio::sync::watch::channel(false);
            svc = Some(tokio::spawn(service::serve(svc_bus, lanes, settings, rx)));
            stop = Some(tx);
            let deadline = Instant::now() + Duration::from_secs(30);
            while !b
                .builders()
                .await
                .unwrap()
                .iter()
                .any(|b| b.label == "lab1" && b.platform == platform && b.ready())
            {
                assert!(Instant::now() < deadline, "lab1 did not register as ready");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        GateRig {
            h,
            b,
            _tmp: tmp,
            seed,
            m1,
            head,
            name: platform.as_str(),
            stop,
            svc,
        }
    }

    async fn rev(&self) -> u64 {
        hgl_ai_build::store::recipe_get(&self.b, "demo", None)
            .await
            .unwrap()
            .unwrap()
            .revision
    }

    async fn key(&self, head: &str, main: &str) -> String {
        hgl_ai_proto::build::verdict_key("demo", 7, self.name, head, main, self.rev().await)
    }

    async fn state(
        &self,
        builds: Option<&crate::builds::GateBuilds>,
        head: &str,
        main: &str,
    ) -> crate::builds::VerdictState {
        crate::builds::verdict_state(Some(&self.b), builds, "demo", 7, self.name, head, main)
            .await
            .unwrap()
    }

    async fn stop(mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(true);
        }
        if let Some(svc) = self.svc.take() {
            tokio::time::timeout(Duration::from_secs(60), svc)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        drop(self.h);
    }
}

fn controller_builds() -> crate::builds::GateBuilds {
    crate::builds::GateBuilds::new(Seat::new("controller").unwrap(), "controller")
}

use hgl_ai_proto::build::BuildJob;

/// What GitHub shows for the wrapper's pins current at `cccccccc` (the compiler's `main`)
/// and pin pull request `n` merged at `merge`.
fn pins_current_gh(n: u64, merge: &str) -> FakeGh {
    let sha = |c: char| c.to_string().repeat(40);
    let sub = |c: char| format!("{{\"type\":\"submodule\",\"sha\":\"{}\"}}", sha(c));
    let pr = fixture("pr-merged.json")
        .replace("\"number\": 7", &format!("\"number\": {n}"))
        .replace(MERGE, merge)
        .replace(HEAD, &sha('d'))
        .replace("codex/980-format-patterns", "codex/pins-compiler-cccccccc");
    FakeGh::default()
        .on(&format!("hgl-project/pulls/{n}"), &pr)
        .on("hgl-compiler/pulls/7", &fixture("pr-merged.json"))
        .on(
            "git/ref/heads/main",
            &format!("{{\"object\":{{\"sha\":\"{}\"}}}}", sha('c')),
        )
        .on("hgl-compiler/contents/spec/hgl_spec", &sub('5'))
        .on("hgl-compiler/contents/spec/hgl_core", &sub('6'))
        .on("hgl-project/contents/hgl-compiler", &sub('c'))
        .on("hgl-project/contents/hgl_spec", &sub('5'))
        .on("hgl-project/contents/hgl_core", &sub('6'))
        // The compiler's pin is a descendant of any merge a test lands (`PINS` evidence).
        .on("hgl-compiler/compare/", "{\"status\":\"ahead\"}")
}

/// `gh` for [`a_pin_landing_finished_by_another_sync_is_done`]: at the first call matching
/// `trigger`, another sync finishes the landing of the pin pull request `n` (its
/// `landed.log` line, its record gone).
struct Racing {
    gh: FakeGh,
    bus: Bus,
    merge: String,
    trigger: &'static str,
    n: u64,
    raced: std::sync::atomic::AtomicBool,
}

impl Racing {
    fn new(gh: FakeGh, bus: Bus, merge: &str, trigger: &'static str, n: u64) -> Racing {
        Racing {
            gh,
            bus,
            merge: merge.into(),
            trigger,
            n,
            raced: Default::default(),
        }
    }
}

/// A fresh `prs` table whose row for the wrapper's pull request `n` reports a bot limit.
async fn bot_limit_row(b: &Bus, n: u64) {
    let text = format!(
        "# read {}\nhgl-project\t{n}\t{}\topen\tlimit\t0\tpass\t{}\n",
        hgl_ai_proto::utc_now_stamp(),
        "d".repeat(40),
        hgl_ai_proto::utc_now_stamp()
    );
    store::put_latest(b, state::KEY_PRS, &text).await.unwrap();
}

impl crate::exec::Gh for Racing {
    crate::exec::fake::scripted_landing!();
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        if args.join(" ").contains(self.trigger)
            && !self.raced.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let line = format!("20261128T000000Z hgl-project #{} {}", self.n, self.merge);
            store::append_bounded(&self.bus, state::KEY_LANDED, &line, 100)
                .await
                .unwrap();
            crate::progress::delete_for_test(&self.bus, "hgl-project", self.n)
                .await
                .unwrap();
        }
        self.gh.exec(args, stdin).await
    }
}

#[path = "tests/live/ahead.rs"]
mod ahead;
#[path = "tests/live/alerts.rs"]
mod alerts;
#[path = "tests/live/at_ready.rs"]
mod at_ready;
#[path = "tests/live/authors.rs"]
mod authors;
#[path = "tests/live/bot.rs"]
mod bot;
#[path = "tests/live/buildwatch.rs"]
mod buildwatch;
#[path = "tests/live/carried.rs"]
mod carried;
#[path = "tests/live/disk.rs"]
mod disk;
#[path = "tests/live/fleet_health.rs"]
mod fleet_health;
#[path = "tests/live/forge_findings.rs"]
mod forge_findings;
#[path = "tests/live/forge_gate.rs"]
pub(crate) mod forge_gate;
#[path = "tests/live/forge_routing.rs"]
mod forge_routing;
#[path = "tests/live/forge_write.rs"]
mod forge_write;
#[path = "tests/live/forgejo.rs"]
mod forgejo;
#[path = "tests/live/gate.rs"]
mod gate;
#[path = "tests/live/git_http.rs"]
mod git_http;
#[path = "tests/live/inbox_held.rs"]
mod inbox_held;
#[path = "tests/live/intake.rs"]
mod intake;
#[path = "tests/live/intent.rs"]
mod intent;
#[path = "tests/live/landing.rs"]
mod landing;
#[path = "tests/live/landing_times.rs"]
mod landing_times;
#[path = "tests/live/lock.rs"]
mod lock;
#[path = "tests/live/merge_ready.rs"]
mod merge_ready;
#[path = "tests/live/operator.rs"]
mod operator;
#[path = "tests/live/pins.rs"]
mod pins;
#[path = "tests/live/pipeline.rs"]
mod pipeline_live;
#[path = "tests/live/precheck.rs"]
mod precheck;
#[path = "tests/live/ready_checks.rs"]
mod ready_checks;
#[path = "tests/live/ready_comment.rs"]
mod ready_comment;
#[path = "tests/live/retarget.rs"]
mod retarget;
#[path = "tests/live/routing.rs"]
mod routing;
#[path = "tests/live/seat_gate.rs"]
mod seat_gate;
#[path = "tests/live/signoff.rs"]
mod signoff;
#[path = "tests/live/table.rs"]
mod table;
#[path = "tests/live/tiers.rs"]
mod tiers;
#[path = "tests/live/train.rs"]
mod train;
#[path = "tests/live/train_front.rs"]
mod train_front;

#[path = "tests/live/power.rs"]
mod power;

#[cfg(feature = "integration-tests")]
#[path = "tests/live/routing_tiers.rs"]
mod routing_tiers;

#[cfg(feature = "integration-tests")]
#[path = "tests/live/review_sets.rs"]
mod review_sets;

#[cfg(feature = "integration-tests")]
#[path = "tests/live/bump_import.rs"]
mod bump_import;
