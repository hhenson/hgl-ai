//! What a builder does with a `build` job it must not run as asked, against a live
//! `nats-server -js` and a local lane: a malformed id, a reply or notify address that may
//! not get receipts, and an id already used for another request. Each is terminated before
//! it touches a path or the hub, and the lane goes on. A rig's fake remote commands are
//! killed and checked gone on every exit path (hgl-ai#1156). Integration tier only
//! (hgl-ai#305, hgl-ai#940): a missing `nats-server` fails the test.

#![cfg(feature = "integration-tests")]

#[path = "jobs/replay.rs"]
mod replay;
#[path = "support/short.rs"]
mod short;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hgl_ai_build::service::{self, Settings};
use hgl_ai_build::store;
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{
    BUILD_VERSION, BuildJob, BuildStatus, BuilderRecord, NotRunCause, SlotUse, reply_seat,
};
use hgl_ai_proto::{Kind, Note, Seat};

/// A live JetStream hub and the token it accepts (hgl-ai-test-hub, hgl-ai#935).
struct Nats(hgl_ai_test_hub::TestHub, String);

impl Nats {
    fn url(&self) -> &str {
        self.0.url()
    }

    fn token(&self) -> &str {
        &self.1
    }
}

fn nats() -> Nats {
    let token = format!("jobs{}", std::process::id());
    let hub = hgl_ai_test_hub::HubOptions::flags()
        .auth_token(&token)
        .require(true)
        .try_start()
        .expect("nats-server is required on PATH in the integration tier");
    Nats(hub, token)
}

fn git(dir: &Path, args: &[&str]) -> String {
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

/// A hub, an origin with two commits, and a running local builder `lab1`.
struct Rig {
    lane: Arc<service::Lane>,
    _nats: Nats,
    _tmp: tempfile::TempDir,
    _socket_tmp: tempfile::TempDir,
    socket_path: PathBuf,
    root: PathBuf,
    bus: Arc<Bus>,
    heads: [String; 2],
    stop: tokio::sync::watch::Sender<bool>,
    /// SIGHUP: hand the lanes over (hgl-ai#1122).
    hup: tokio::sync::watch::Sender<bool>,
    /// The binary replaced (hgl-ai#1136): finish the running jobs, take no new one.
    drain: tokio::sync::watch::Sender<bool>,
    svc: Option<tokio::task::JoinHandle<Result<(), service::ServiceError>>>,
    cfg: hgl_ai_config::Config,
    settings: Settings,
    /// Cuts the service's connection to the hub (a partition).
    cut: Option<Arc<std::sync::atomic::AtomicBool>>,
}

/// Runs on the hub (its bus, URL and token) before the service starts.
type Before = Box<
    dyn Fn(
        &Arc<Bus>,
        &str,
        &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
>;

#[derive(Default)]
struct Opts {
    can_sleep: bool,
    locks_max_age: Option<Duration>,
    proxy: bool,
    remote: bool,
    block_remote_owner: bool,
    concurrency: Option<u32>,
    step_memory_gib: Option<u32>,
    toolchains: Option<Vec<String>>,
    heartbeat: Option<Duration>,
    /// Runs on the hub before the service starts.
    before: Option<Before>,
    /// A scripted denial from the startup probe.
    verdict_write_denial: Option<String>,
    /// The pull requests "GitHub" reports merged or closed; the rest are open.
    ended: Option<Vec<u64>>,
    /// The rig's builder builds Rust: a macOS session lane provisions its rustup home.
    rust: bool,
    /// Admit identical jobs as one build (BUILD-26); the other tests count executions.
    dedupe: bool,
    /// Controlled clock for lease refresh and expiry tests.
    lease_clock: Option<Arc<dyn service::LeaseClock>>,
}

/// The fake `ssh`; its POSIX remotes run the test build of the remote helper.
fn fake_ssh() -> PathBuf {
    hgl_ai_build::exec::ssh::set_helper_source(PathBuf::from(env!(
        "CARGO_BIN_EXE_hgl-ai-remote-helper"
    )));
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/fake-ssh")
}

/// A profile charge that lost its ledger must return the delivery to
/// JetStream with its reason before the next heartbeat shuts the lane down.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fenced_pool_requeues_the_claim_instead_of_publishing_not_run() {
    use hgl_ai_build::exec::record::{Container, Record, Records};
    let Some(r) = Rig::start_with(Opts {
        step_memory_gib: Some(1),
        heartbeat: Some(Duration::from_secs(3600)),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    store::recipe_put(
        &r.bus,
        "repo='demo'\n[[step]]\nname='quick'\nrun='true'\nmemcap_gb=1\n",
        None,
    )
    .await
    .unwrap();
    // Wait for startup and takeover before introducing the lost charge.
    let first = r.job(&hgl_ai_proto::build::new_build_id(), &r.heads[0]);
    r.send(&first).await;
    assert_eq!(r.receipt(&first.id).await.status, BuildStatus::Pass);
    let records = Records::new(r.cfg.work_root().unwrap().join("builder/records"));
    let orphan = records
        .create(Record {
            nonce: "0123456789abcdef0123456789abcdef".into(),
            what: "step".into(),
            owner: 42,
            roots: vec![],
            container: Container::Profile {
                sid: 123,
                leader: 456,
                cap_bytes: 60,
            },
        })
        .unwrap();
    let job = r.job(&hgl_ai_proto::build::new_build_id(), &r.heads[1]);
    let mut run = r.watch_run(&job.id).await;
    r.send(&job).await;
    let reason = run
        .run("fenced job did not requeue", |s| {
            assert!(!s.status.is_final(), "{s:?}");
            (s.status == BuildStatus::Queued
                && s.reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("step profile still holds 60 bytes")))
            .then(|| s.reason.clone().unwrap())
        })
        .await;
    let marker = std::fs::read(r.lane.logs.join(&job.id).join("requeued")).unwrap();
    assert_eq!(&marker[8..], reason.as_bytes());
    orphan.remove().unwrap();
    r.stop().await;
}

const FENCE_REASON: &str = "step admission fenced: census failed";

/// What remains when cleanup exhausted both the queued write and the NAK.
async fn leave_fenced(r: &Rig, job: &BuildJob) -> hgl_ai_bus::Delivery {
    r.send(job).await;
    let delivery = take_as_former(r, &job.id).await;
    let mut running = hgl_ai_build::request::queued(job, &r.lane.record());
    running.status = BuildStatus::Running;
    running.recipe_rev = Some(42);
    running.reoffered_from = Some("other".into());
    store::run_put(&r.bus, &running).await.unwrap();
    let dir = r.lane.logs.join(&job.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("request.json"), serde_json::to_vec(&job).unwrap()).unwrap();
    let mut marker = delivery.seq.to_be_bytes().to_vec();
    marker.extend_from_slice(FENCE_REASON.as_bytes());
    std::fs::write(dir.join("requeued"), marker).unwrap();
    delivery
}

#[tokio::test]
async fn a_fence_survives_a_lost_shutdown_write_and_delayed_redelivery() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    let job = r.job(&hgl_ai_proto::build::new_build_id(), &r.heads[0]);
    let delivery = leave_fenced(&r, &job).await;
    let running = store::run_get(&r.bus, &job.id).await.unwrap().unwrap();
    let reason = FENCE_REASON;
    let gate = service::gate_key("lab1");
    r.bus.state_put(&gate, "drain").await.unwrap();
    let mut run = r.watch_run_current(&job.id).await;
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    run.run("startup did not recover the fence", |s| {
        assert_eq!(s.status, BuildStatus::Queued);
        assert_eq!(s.reason.as_deref(), Some(reason));
        assert_eq!(s.recipe_rev, running.recipe_rev);
        assert_eq!(s.reoffered_from, running.reoffered_from);
        Some(())
    })
    .await;

    // Also exercise redelivery when the startup scan missed the marker.
    store::run_put(&r.bus, &running).await.unwrap();
    let mut run = r.watch_run_current(&job.id).await;
    delivery.nak(Duration::ZERO).await.unwrap();
    run.run("redelivery lost the fence", |s| {
        assert_eq!(s.status, BuildStatus::Queued);
        assert_eq!(s.reason.as_deref(), Some(reason));
        (s.queue_position == Some(1)).then_some(())
    })
    .await;
    r.bus.state_del(&gate).await.unwrap();
    assert_eq!(r.receipt(&job.id).await.status, BuildStatus::Pass);
    assert!(!r.lane.logs.join(&job.id).join("requeued").exists());
    r.stop().await;
}

/// A note can be older than its local marker. Check both sides of the
/// startup write, including a hole above the stream retention floor.
#[tokio::test]
async fn a_fence_stops_when_the_note_expires_before_or_after_recovery() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    let kept = r.job(&hgl_ai_proto::build::new_build_id(), &r.heads[0]);
    let gone = r.job(&hgl_ai_proto::build::new_build_id(), &r.heads[1]);
    let first = leave_fenced(&r, &kept).await;
    let second = leave_fenced(&r, &gone).await;
    let client = async_nats::ConnectOptions::with_token(r._nats.token().to_string())
        .connect(r._nats.url())
        .await
        .unwrap();
    let stream = async_nats::jetstream::new(client)
        .get_stream(hgl_ai_proto::STREAM_NOTES)
        .await
        .unwrap();
    stream.delete_message(second.seq).await.unwrap();
    let mut expired = r.watch_run_current(&gone.id).await;
    let mut recovered = r.watch_run_current(&kept.id).await;
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    expired
        .run("startup queued a missing note", |s| {
            assert_eq!(s.status, BuildStatus::Stopped);
            assert_eq!(s.reason.as_deref(), Some("owner restarted"));
            Some(())
        })
        .await;
    recovered
        .run("startup lost the retained retry", |s| {
            assert_eq!(s.status, BuildStatus::Queued);
            assert_eq!(s.reason.as_deref(), Some(FENCE_REASON));
            Some(())
        })
        .await;
    stream.delete_message(first.seq).await.unwrap();
    trigger_builder_sweep(&r, chrono::Utc::now().timestamp()).await;
    recovered
        .run("sweep left an expired retry queued", |s| {
            assert_eq!(s.status, BuildStatus::Stopped);
            assert_eq!(
                s.reason.as_deref(),
                Some("owner confirmed the build is gone")
            );
            Some(())
        })
        .await;
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_lane_rejects_an_impossible_job_estimate() {
    let Some(r) = Rig::start_with(Opts {
        step_memory_gib: Some(1),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let recipe = "repo='demo'\n[[step]]\nname='large'\nrun='exit 42'\nmemcap_gb=2\nmemory_per_job_mib=2048\n";
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let job = r.job(&hgl_ai_proto::build::new_build_id(), &r.heads[0]);
    r.send(&job).await;
    let summary = r.receipt(&job.id).await;
    assert_eq!(summary.status, BuildStatus::NotRun, "{summary:?}");
    assert_eq!(summary.steps.len(), 1);
    assert!(
        summary.steps[0]
            .reason
            .as_ref()
            .unwrap()
            .contains("2147483648 bytes")
    );
    assert!(summary.steps[0].log.is_none());
    assert!(summary.steps[0].start_offset_ms.is_none());
    r.stop().await;
}

/// A TCP proxy to the hub at `url`; setting the flag drops everything both ways while the
/// connections stay open, as a partition does.
async fn tcp_proxy(url: &str) -> (String, Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let target = url.trim_start_matches("nats://").to_string();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let cut = Arc::new(AtomicBool::new(false));
    let c = cut.clone();
    tokio::spawn(async move {
        while let Ok((inbound, _)) = l.accept().await {
            let Ok(outbound) = tokio::net::TcpStream::connect(&target).await else {
                continue;
            };
            let (ri, wi) = inbound.into_split();
            let (ro, wo) = outbound.into_split();
            for (mut r, mut w) in [
                (
                    Box::new(ri) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
                    Box::new(wo) as Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
                ),
                (
                    Box::new(ro) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
                    Box::new(wi) as Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
                ),
            ] {
                let c = c.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 << 10];
                    loop {
                        let n = match r.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        if !c.load(Ordering::SeqCst) && w.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    (format!("nats://127.0.0.1:{port}"), cut)
}

impl Rig {
    async fn start() -> Option<Rig> {
        Rig::start_with(Opts::default()).await
    }

    async fn start_with(o: Opts) -> Option<Rig> {
        Self::start_on(o, nats()).await
    }

    async fn start_on(o: Opts, n: Nats) -> Option<Rig> {
        let bus = Arc::new(
            Bus::connect_url(n.url(), Some(n.token().to_string()))
                .await
                .unwrap(),
        );
        bus.provision_with(hgl_ai_bus::ProvisionOptions {
            locks_max_age: o.locks_max_age.unwrap_or(hgl_ai_bus::LOCKS_MAX_AGE),
        })
        .await
        .unwrap();
        // The service's own connection, through a proxy the test can cut.
        let (svc_bus, cut) = match o.proxy {
            false => (bus.clone(), None),
            true => {
                let (url, cut) = tcp_proxy(n.url()).await;
                (
                    Arc::new(
                        Bus::connect_url(&url, Some(n.token().to_string()))
                            .await
                            .unwrap(),
                    ),
                    Some(cut),
                )
            }
        };
        let tmp = tempfile::Builder::new().prefix("hbr").tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let bare = root.join("origin.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
        git(&root, &["clone", "--quiet", bare.to_str().unwrap(), "seed"]);
        let seed = root.join("seed");
        git(&seed, &["checkout", "--quiet", "-b", "main"]);
        let mut heads = Vec::new();
        for (i, text) in ["one\n", "two\n"].iter().enumerate() {
            std::fs::write(seed.join("f.txt"), text).unwrap();
            git(&seed, &["add", "f.txt"]);
            git(&seed, &["commit", "--quiet", "-m", &format!("c{i}")]);
            heads.push(git(&seed, &["rev-parse", "HEAD"]));
        }
        git(&seed, &["push", "--quiet", "origin", "main"]);
        let recipe = "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"test -f f.txt\"\nmemcap_gb = 1\ntime = \"2m\"\n";
        store::recipe_put(&bus, recipe, None).await.unwrap();
        // The ssh handover tests need the lane's own control socket, also on a macOS
        // builder step whose TMPDIR is too long for sun_path (hgl-ai#1162).
        let (socket_tmp, socket_path) = short::socket_tempdir("win1");
        let mut cfg = hgl_ai_config::Config::new("lab1");
        cfg.power.can_sleep = o.can_sleep;
        cfg.paths.work_root = root.join("work").display().to_string();
        cfg.paths.data_dir = root.join("data").display().to_string();
        cfg.builder.toolchains = o.toolchains.unwrap_or_else(|| vec!["git".into()]);
        // Most of the rig's jobs build no Rust: a macOS session lane seeds no toolchain for
        // them (hgl-ai#778).
        cfg.builder.rust = o.rust;
        cfg.builder.dedupe = o.dedupe;
        cfg.builder.step_memory_gib = o.step_memory_gib;
        cfg.builder.step_reserve_gib = o.step_memory_gib.map(|_| 0);
        if let Some(concurrency) = o.concurrency {
            cfg.builder.concurrency = concurrency;
        }
        if o.remote {
            let state = root.join("winbox");
            std::fs::create_dir_all(&state).unwrap();
            if o.block_remote_owner {
                std::fs::write(state.join("down"), "").unwrap();
                std::fs::create_dir_all(root.join("remote")).unwrap();
                std::fs::write(root.join("remote/owner"), "").unwrap();
            }
            cfg.builder.remote.push(
                toml::from_str(&format!(
                    "platform = \"windows\"\nssh = \"{}\"\nwork_dir = \"{}\"\nshell = \"sh\"\nlabel = \"win1\"\n",
                    state.display(),
                    root.join("remote").display()
                ))
                .unwrap(),
            );
        }
        if let Some(f) = &o.before {
            f(&bus, n.url(), n.token()).await;
        }
        let mut lanes =
            service::lanes_with(&cfg, fake_ssh(), |label, alias, program, _, dialect| {
                use hgl_ai_build::exec::ssh::Conn;
                if short::fits(&socket_path, label) {
                    Conn::new(label, alias, program, &socket_path, dialect)
                } else {
                    let conn = Conn::direct(label, alias, program, &socket_path, dialect)?;
                    assert!(conn.opts().iter().any(|o| o == "ControlPath=none"));
                    Ok(conn)
                }
            })
            .unwrap();
        if let Some(clock) = o.lease_clock {
            for lane in &mut lanes {
                Arc::get_mut(lane)
                    .expect("lane unshared before serve")
                    .set_lease_clock(clock.clone());
            }
        }
        let origin = bare.display().to_string();
        let settings = Settings {
            author: hgl_ai_config::install::InstallProfile::legacy()
                .builder_git
                .clone(),
            clone_url: Arc::new(move |_| origin.clone()),
            toolchains: cfg.builder.toolchains.clone(),
            heartbeat: o.heartbeat.unwrap_or(Duration::from_millis(300)),
            verdict_write_denial: o.verdict_write_denial,
            pr_ended: o.ended.clone().map(|ended| {
                let f: store::PrEnded = Arc::new(move |_repo: String, pr: u64| {
                    let yes = ended.contains(&pr);
                    Box::pin(async move { Ok(yes) })
                });
                f
            }),
            wait_for_outgoing: false,
            handover_timeout: None,
        };
        let (stop, rx) = tokio::sync::watch::channel(false);
        let (hup, hup_rx) = tokio::sync::watch::channel(false);
        let (drain, drain_rx) = tokio::sync::watch::channel(false);
        let lane = lanes[0].clone();
        let svc = tokio::spawn(service::serve_with(
            svc_bus,
            lanes,
            settings.clone(),
            rx,
            hup_rx,
            drain_rx,
        ));
        Some(Rig {
            lane,
            cut,
            cfg,
            settings,
            _nats: n,
            _tmp: tmp,
            _socket_tmp: socket_tmp,
            socket_path: socket_path.clone(),
            root,
            bus,
            heads: [heads[0].clone(), heads[1].clone()],
            stop,
            hup,
            drain,
            svc: Some(svc),
        })
    }

    fn job(&self, id: &str, head: &str) -> BuildJob {
        BuildJob {
            worktree_trigger: None,
            at_ready: false,
            train_base: Vec::new(),
            v: BUILD_VERSION,
            id: id.into(),
            repo: "demo".into(),
            head: head.into(),
            base: None,
            issue: 0,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: None,
            full: false,
            reply_to: reply_seat(id).unwrap_or_else(|_| Seat::new("r-x").unwrap()),
            notify: None,
            requester: "w1".into(),
        }
    }

    async fn send(&self, j: &BuildJob) {
        self.send_to(j, "builder-lab1").await;
    }

    async fn send_to(&self, j: &BuildJob, inbox: &str) {
        let mut n = Note::new(
            Seat::new("w1").unwrap(),
            Seat::new(inbox).unwrap(),
            Kind::Build,
            serde_json::to_string(j).unwrap(),
        );
        n.repo = Some(j.repo.clone());
        n.head = Some(j.head.clone());
        self.bus.send(&n).await.unwrap();
    }

    /// The receipt of a valid job, proving the lane still takes jobs.
    async fn receipt(&self, id: &str) -> hgl_ai_proto::build::Summary {
        let n = self
            .bus
            .reply_wait(&reply_seat(id).unwrap(), WATCHDOG)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("no receipt for {id}: the lane is stuck"));
        store::parse_receipt(&n, id).unwrap()
    }

    /// Every write to `key` of `bucket` from now on (hgl-ai#1939). Start it before the
    /// action whose writes it judges.
    async fn watch(&self, bucket: &str, key: &str) -> KeyWatch {
        let client = async_nats::ConnectOptions::with_token(self._nats.token().to_string())
            .connect(self._nats.url())
            .await
            .unwrap();
        let kv = async_nats::jetstream::new(client)
            .get_key_value(bucket)
            .await
            .unwrap();
        KeyWatch(kv.watch_with_history(key).await.unwrap())
    }

    /// Subsequent writes to `key` of `bucket`, omitting earlier history revisions.
    /// Subscribe before reading the current state so no intervening write is missed.
    async fn watch_current(&self, bucket: &str, key: &str) -> KeyWatch {
        let client = async_nats::ConnectOptions::with_token(self._nats.token().to_string())
            .connect(self._nats.url())
            .await
            .unwrap();
        let kv = async_nats::jetstream::new(client)
            .get_key_value(bucket)
            .await
            .unwrap();
        KeyWatch(kv.watch(key).await.unwrap())
    }

    /// [`Rig::watch`] on the run record of `id`.
    async fn watch_run(&self, id: &str) -> KeyWatch {
        self.watch(
            hgl_ai_proto::build::KV_BUILD,
            &hgl_ai_proto::build::run_key(id),
        )
        .await
    }

    /// [`Rig::watch_current`] on the run record of `id`.
    async fn watch_run_current(&self, id: &str) -> KeyWatch {
        self.watch_current(
            hgl_ai_proto::build::KV_BUILD,
            &hgl_ai_proto::build::run_key(id),
        )
        .await
    }

    /// [`Rig::watch`] on the builder record of `label`.
    async fn watch_builder(&self, label: &str) -> KeyWatch {
        self.watch(
            hgl_ai_proto::KV_HOSTS,
            &hgl_ai_proto::build::builder_key(label),
        )
        .await
    }

    /// Stream sequence of the last note to `seat`, if any.
    async fn last_seq(&self, seat: &str) -> Option<u64> {
        let client = async_nats::ConnectOptions::with_token(self._nats.token().to_string())
            .connect(self._nats.url())
            .await
            .unwrap();
        let js = async_nats::jetstream::new(client);
        let stream = js.get_stream("HGL_NOTES").await.unwrap();
        stream
            .get_last_raw_message_by_subject(&format!("hgl.notes.{seat}"))
            .await
            .ok()
            .map(|m| m.sequence)
    }

    /// Age every note out of the notes stream, as its 14-day `max_age` does (here made a
    /// second for the moment): what the stream no longer keeps is never handed out again.
    async fn age_out_notes(&self) {
        let client = async_nats::ConnectOptions::with_token(self._nats.token().to_string())
            .connect(self._nats.url())
            .await
            .unwrap();
        let js = async_nats::jetstream::new(client);
        let stream = js.get_stream("HGL_NOTES").await.unwrap();
        let kept = stream.cached_info().config.clone();
        let mut short = kept.clone();
        short.max_age = Duration::from_secs(1);
        short.duplicate_window = Duration::from_millis(500);
        js.update_stream(&short).await.unwrap();
        until("the notes did not age out", || async {
            let s = js.get_stream("HGL_NOTES").await.unwrap();
            s.cached_info().state.messages == 0
        })
        .await;
        js.update_stream(&kept).await.unwrap();
    }

    /// Remove the notes below stream sequence `seq` from the head of the notes stream, as
    /// its `max_age` ages the oldest out: the hub no longer counts them as handed out.
    async fn age_out_notes_below(&self, seq: u64) {
        let client = async_nats::ConnectOptions::with_token(self._nats.token().to_string())
            .connect(self._nats.url())
            .await
            .unwrap();
        let js = async_nats::jetstream::new(client);
        let stream = js.get_stream("HGL_NOTES").await.unwrap();
        stream.purge().sequence(seq).await.unwrap();
        let first = js.get_stream("HGL_NOTES").await.unwrap();
        assert_eq!(first.cached_info().state.first_sequence, seq);
    }

    /// The builder inbox's consumer as the hub counts it: handed out and not acknowledged,
    /// not handed out yet, and its cap.
    async fn inbox_counts(&self) -> (u64, u64, i64) {
        let client = async_nats::ConnectOptions::with_token(self._nats.token().to_string())
            .connect(self._nats.url())
            .await
            .unwrap();
        let js = async_nats::jetstream::new(client);
        let stream = js.get_stream("HGL_NOTES").await.unwrap();
        let info = stream
            .consumer_info(Seat::new("builder-lab1").unwrap().consumer())
            .await
            .unwrap();
        (
            info.num_ack_pending as u64,
            info.num_pending,
            info.config.max_ack_pending,
        )
    }

    /// Another builder service with this one's configuration (a second `builder run`).
    fn second(
        &self,
    ) -> (
        tokio::sync::watch::Sender<bool>,
        tokio::task::JoinHandle<Result<(), service::ServiceError>>,
    ) {
        let lanes = service::lanes(&self.cfg, PathBuf::from("ssh")).unwrap();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let h = tokio::spawn(service::serve(
            self.bus.clone(),
            lanes,
            self.settings.clone(),
            rx,
        ));
        (tx, h)
    }

    /// The incoming builder of a handover, with configuration `cfg` (as its service
    /// manager starts it: waiting for the outgoing one to give up the label).
    fn incoming(
        &self,
        cfg: &hgl_ai_config::Config,
        timeout: Option<Duration>,
    ) -> (
        tokio::sync::watch::Sender<bool>,
        tokio::sync::watch::Sender<bool>,
        tokio::task::JoinHandle<Result<(), service::ServiceError>>,
    ) {
        let sockets = self.socket_path.clone();
        let lanes =
            service::lanes_with(cfg, fake_ssh(), move |label, alias, program, _, dialect| {
                hgl_ai_build::exec::ssh::Conn::new(label, alias, program, &sockets, dialect)
            })
            .unwrap();
        let settings = Settings {
            wait_for_outgoing: true,
            handover_timeout: timeout,
            ..self.settings.clone()
        };
        let (tx, rx) = tokio::sync::watch::channel(false);
        let (hup, hup_rx) = tokio::sync::watch::channel(false);
        let h = tokio::spawn(service::serve_with_handover(
            self.bus.clone(),
            lanes,
            settings,
            rx,
            hup_rx,
        ));
        (tx, hup, h)
    }

    /// Stop the builder service; the hub stays.
    async fn halt(&mut self) {
        let _ = self.stop.send(true);
        if let Some(svc) = self.svc.take() {
            tokio::time::timeout(Duration::from_secs(60), svc)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }

    async fn stop(mut self) {
        self.halt().await;
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        // A test that returns or panics before it stops the service still ends its lane:
        // no more ssh masters are started.
        let _ = self.stop.send(true);
        drop(Leftovers {
            root: self.root.clone(),
        });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn default_builder_refreshes_tools_when_an_active_recipe_changes() {
    const INITIAL: &str = "
repo = 'demo'
[[step]]
name = 'test'
run = 'true'
needs = ['tool:sh']
[[step]]
name = 'windows-only'
run.windows = 'echo ok'
needs = ['tool:hgl-windows-only-fixture']
";
    const UPDATED: &str = "
repo = 'demo'
[[step]]
name = 'test'
run = 'true'
needs = ['tool:dirname', 'tool:hgl-missing-fixture']
";
    let Some(rig) = Rig::start_with(Opts {
        can_sleep: true,
        toolchains: Some(hgl_ai_config::Builder::default().toolchains),
        // The refresh must happen on activation, before the ordinary reprobe several
        // minutes later. The condition wait below allows many heartbeats.
        heartbeat: Some(Duration::from_secs(5)),
        before: Some(Box::new(|bus, _, _| {
            let bus = bus.clone();
            Box::pin(async move {
                store::recipe_put(&bus, INITIAL, None).await.unwrap();
                store::recipe_import(
                    &bus,
                    &UPDATED.replace("hgl-missing-fixture", "hgl-review-only-fixture"),
                    None,
                    Some(&Seat::new("w1").unwrap()),
                )
                .await
                .unwrap();
            })
        })),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    async fn advertised(bus: &Bus, tool: &str) -> BuilderRecord {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let Some(record) = bus
                    .builders()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|b| b.label == "lab1" && b.toolchains.contains_key(tool))
                {
                    break record;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("builder never advertised {tool}"))
    }

    let initial = advertised(&rig.bus, "sh").await;
    assert!(initial.toolchains["git"].starts_with("git version"));
    for tool in [
        "hgl-windows-only-fixture",
        "hgl-review-only-fixture",
        "dirname",
    ] {
        assert!(!initial.toolchains.contains_key(tool), "{initial:?}");
        assert!(!initial.missing_toolchains.contains(tool), "{initial:?}");
    }

    store::recipe_put(&rig.bus, UPDATED, None).await.unwrap();
    let refreshed = advertised(&rig.bus, "dirname").await;
    assert!(!refreshed.toolchains.contains_key("sh"), "{refreshed:?}");
    assert!(refreshed.missing_toolchains.contains("hgl-missing-fixture"));
    rig.stop().await;
}

/// What a rig's fake remote leaves running, and the check that nothing is (hgl-ai#1156).
///
/// Remote commands run on this host through `tests/support/fake-ssh`. A dropped
/// connection lets the command go on, as on a real remote, so a test that ends while the
/// command waits would leave its `sh -c` and `sleep` in the transient systemd scope of
/// the build step, keeping the scope loaded and the work directory open. Every process of
/// a rig names the rig's root in its arguments (the fake remote's state, work directory,
/// marks and files), which no other test's do; descendants that name nothing (a `sleep`)
/// are killed with their parent.
struct Leftovers {
    root: PathBuf,
}

impl Leftovers {
    /// The live processes of the rig and their descendants, with their arguments.
    fn live(&self) -> Vec<(u32, String)> {
        live(&self.root)
    }
}

/// The live processes naming `root` and their descendants, with their arguments.
fn live(root: &Path) -> Vec<(u32, String)> {
    use hgl_ai_cap::procs;
    let me = std::process::id();
    let table = procs::list();
    let root = root.to_string_lossy();
    let mut named: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut args: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
    for p in &table {
        if p.pid == me || p.zombie {
            continue;
        }
        let Ok(proc) = procs::Process::open(p.pid) else {
            continue;
        };
        let Ok(id) = proc.identity() else {
            continue;
        };
        if id
            .args
            .iter()
            .any(|a| a.to_string_lossy().contains(root.as_ref()))
        {
            named.insert(p.pid);
            let text: Vec<String> = id.args.iter().map(|a| a.to_string_lossy().into()).collect();
            args.insert(p.pid, text.join(" "));
        }
    }
    let mut found = named;
    loop {
        let more: Vec<u32> = table
            .iter()
            .filter(|p| !p.zombie && found.contains(&p.ppid) && !found.contains(&p.pid))
            .map(|p| p.pid)
            .collect();
        if more.is_empty() {
            break;
        }
        found.extend(more);
    }
    found.remove(&me);
    let mut out: Vec<(u32, String)> = found
        .into_iter()
        .map(|pid| {
            let args = args.get(&pid).cloned().unwrap_or_else(|| {
                procs::Process::open(pid)
                    .and_then(|p| p.identity())
                    .map(|id| {
                        id.args
                            .iter()
                            .map(|a| a.to_string_lossy())
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default()
            });
            (pid, args)
        })
        .collect();
    out.sort_unstable_by_key(|(pid, _)| *pid);
    out
}

impl Drop for Leftovers {
    fn drop(&mut self) {
        // Generous watchdog (AGENTS.md): a killed tree is gone in milliseconds, and the
        // scope leaves with it. A test that panicked is already failing: only report.
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut empty = 0;
        loop {
            let left = self.live();
            if left.is_empty() {
                // A service that is still stopping may start one more master; see it gone
                // too before the rig lets go of the runtime.
                empty += 1;
                if empty >= 3 {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            empty = 0;
            for (pid, _) in &left {
                if let Ok(proc) = hgl_ai_cap::procs::Process::open(*pid) {
                    let _ = proc.signal(libc::SIGKILL);
                }
            }
            if Instant::now() >= deadline {
                let left = left
                    .iter()
                    .map(|(pid, args)| format!("{pid}{}: {args}", transient_scope(*pid)))
                    .collect::<Vec<_>>()
                    .join("; ");
                let why = format!(
                    "the test left processes behind (on Linux a transient systemd scope stays loaded with them): {left}"
                );
                if std::thread::panicking() {
                    eprintln!("hgl-ai: {why}");
                } else {
                    panic!("{why}");
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// ` in run-….scope`, when the process is in a transient systemd scope (Linux).
fn transient_scope(pid: u32) -> String {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return String::new();
    };
    let Some(cg) = text.lines().find_map(|l| l.strip_prefix("0::")) else {
        return String::new();
    };
    match cg.rsplit('/').next() {
        Some(scope) if scope.ends_with(".scope") => format!(" in {scope}"),
        _ => String::new(),
    }
}

/// hgl-ai#1156: the guard finds a remote command by the rig root in its arguments, kills
/// it and its `sleep` children, and leaves none behind. Without the kill the shell and its
/// children would stay in the test step's transient systemd scope.
#[test]
fn a_fake_remote_command_and_its_sleep_children_are_reaped() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let go = root.join("go");
    // The shape of the deadline test's remote step: a shell that names the root and
    // waits on a `sleep` child. The child is started before the shell says so, and lives
    // until killed, so reading the line is the whole start-up wait: there is no poll of
    // the process table for a short-lived `sleep` to be caught in (hgl-ai#1244).
    let script = format!(
        "sleep 600 & echo started; while [ ! -e {} ]; do wait; done",
        go.display()
    );
    let mut child = Command::new("sh")
        .args(["-c", &script])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Dropped on a failed assertion too, so a panic does not leave the shell and its sleep.
    let guard = Leftovers { root: root.clone() };
    let mut started = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(child.stdout.take().unwrap()),
        &mut started,
    )
    .unwrap();
    assert_eq!(started.trim(), "started", "the remote shell did not start");
    assert!(
        live(&root).len() >= 2,
        "the guard sees the remote shell and its sleep"
    );
    drop(guard);
    assert!(
        live(&root).is_empty(),
        "the guard left a process of the test behind"
    );
    assert!(child.try_wait().unwrap().is_some(), "the shell is reaped");
}

/// The build slots of hgl-ai#1064: a change's checkout is updated in place across its
/// heads, so the second build of a one-file change compiles only what depends on that
/// file, and two changes never share intermediates. A failed build keeps its slot, and
/// each summary says whether the build started warm or cold (hgl-ai#1065).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_keeps_its_slot_and_two_changes_never_share_one() {
    let cargo_version = Command::new("cargo").arg("--version").output().unwrap();
    assert!(cargo_version.status.success());
    let version = String::from_utf8(cargo_version.stdout).unwrap();
    if version
        .split_whitespace()
        .nth(1)
        .is_some_and(|v| v.starts_with("1.89.") || v.starts_with("1.90."))
    {
        eprintln!("skipped: Cargo 1.91 is needed for separate build and target dirs");
        return;
    }
    // Its steps build Rust: the lane provisions its own rustup home.
    let Some(r) = Rig::start_with(Opts {
        rust: true,
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    // A workspace: `app` uses `leaf` and a vendored registry crate; `other` is apart.
    let seed = r.root.join("seed");
    let write = |path: &str, text: &str| {
        let path = seed.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "vendor/cache-dep/Cargo.toml",
        "[package]\nname = \"cache-dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        "vendor/cache-dep/src/lib.rs",
        "pub fn prefix() -> &'static str { \"leaf=\" }",
    );
    write(
        "vendor/cache-dep/.cargo-checksum.json",
        r#"{"files":{},"package":null}"#,
    );
    write(
        ".cargo/config.toml",
        "[source.crates-io]\nreplace-with='fixture'\n[source.fixture]\ndirectory='vendor'\n",
    );
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\", \"leaf\", \"other\"]\nresolver = \"2\"\n",
    );
    let package = |name: &str, deps: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\n{deps}"
        )
    };
    write(
        "app/Cargo.toml",
        &package(
            "app",
            "leaf = { path = \"../leaf\" }\ncache-dep = \"=0.1.0\"\n",
        ),
    );
    write(
        "app/src/main.rs",
        "fn main() { print!(\"{}{}\", cache_dep::prefix(), leaf::value()); }",
    );
    write("leaf/Cargo.toml", &package("leaf", ""));
    write("other/Cargo.toml", &package("other", ""));
    write("other/src/lib.rs", "pub fn other() -> u32 { 2 }");
    let commit = |branch: &str, value: &str| {
        write(
            "leaf/src/lib.rs",
            &format!("pub fn value() -> u32 {{ {value} }}"),
        );
        write("expect.txt", &format!("leaf={value}"));
        git(&seed, &["checkout", "-qB", branch]);
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-qm", branch]);
        git(&seed, &["push", "-qf", "origin", branch]);
        git(&seed, &["rev-parse", "HEAD"])
    };
    commit("main", "0");
    let first = commit("change-1", "1");
    let broken = commit("change-1", "\"one\"");
    let second = commit("change-1", "11");
    git(&seed, &["checkout", "-q", "main"]);
    let other = commit("change-2", "2");

    let recipe = r#"
repo = "demo"
[[step]]
name = "compile"
cargo_group = "app"
run = 'CARGO_HOME="$TMPDIR/cargo-home" cargo build --offline -v --color never'
memcap_gb = 4
[[step]]
name = "run"
cargo_group = "app"
needs = ["step:compile"]
run = 'test "$("$CARGO_TARGET_DIR/debug/app")" = "$(cat expect.txt)"'
time = "30s"
"#;
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let logs = r.root.join("work/builder/logs/lab1");
    let build_as = async |head: &str, pr: u64, status: BuildStatus, slot: SlotUse| {
        let mut job = r.job(&hgl_ai_proto::build::new_build_id(), head);
        job.base = Some("main".into());
        job.issue = pr;
        send_pr(&r, &job).await;
        let receipt = r.receipt(&job.id).await;
        assert_eq!(receipt.status, status, "{receipt:?}");
        assert_eq!(receipt.slot, Some(slot), "{receipt:?}");
        std::fs::read_to_string(logs.join(&job.id).join("compile.log")).unwrap()
    };
    let build = async |head: &str, pr: u64, slot: SlotUse| {
        build_as(head, pr, BuildStatus::Pass, slot).await
    };
    let slots = r
        .root
        .join("work/builder/cargo-cache")
        .join(hgl_ai_proto::build::Platform::current().unwrap().as_str());
    let checkouts = || -> Vec<PathBuf> {
        let mut dirs: Vec<_> = std::fs::read_dir(&slots)
            .unwrap()
            .map(|e| e.unwrap().path().join("src"))
            .collect();
        dirs.sort();
        dirs
    };
    let mtime = |src: &Path| {
        std::fs::metadata(src.join("other/src/lib.rs"))
            .unwrap()
            .modified()
            .unwrap()
    };

    let log = build(&first, 1, SlotUse::Cold).await;
    assert!(log.contains("Compiling cache-dep"), "{log}");
    let [src] = &checkouts()[..] else {
        panic!("one slot: {:?}", checkouts())
    };
    let group = src.parent().unwrap().join("groups/app");
    assert!(group.join("target/debug/app").is_file());
    assert!(group.join("intermediates").is_dir());
    let untouched = mtime(src);
    // A step can write the checkout: a repository planted in place of its `.git` is
    // never used.
    std::fs::remove_file(src.join(".git")).unwrap();
    git(src, &["init", "-q", "--bare", ".git"]);
    let planted = r.root.join("planted");
    let hook = r.root.join("fsmonitor.sh");
    std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", planted.display())).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let planted_git = src.join(".git");
    git(&planted_git, &["config", "core.bare", "false"]);
    git(
        &planted_git,
        &["config", "core.fsmonitor", hook.to_str().unwrap()],
    );

    // A head that does not compile: the build fails and the change keeps its slot.
    let log = build_as(&broken, 1, BuildStatus::Fail, SlotUse::Warm).await;
    assert!(log.contains("Compiling leaf"), "{log}");
    assert_eq!(
        checkouts(),
        std::slice::from_ref(src),
        "a failed build kept its slot"
    );

    // The change's next head: only `leaf` and what depends on it compile.
    let log = build(&second, 1, SlotUse::Warm).await;
    for fresh in ["Fresh cache-dep", "Fresh other"] {
        assert!(log.contains(fresh), "{fresh}: {log}");
    }
    for compiled in ["Compiling leaf", "Compiling app"] {
        assert!(log.contains(compiled), "{compiled}: {log}");
    }
    assert_eq!(
        checkouts(),
        std::slice::from_ref(src),
        "the change kept its slot"
    );
    assert_eq!(mtime(src), untouched, "an unchanged file kept its time");
    assert!(
        !planted.exists(),
        "ran the planted repository's configuration"
    );

    // hgl-ai#1066: an explicit cold build of this same change starts from scratch even
    // though its warm slot is idle, and leaves that slot and its checkout untouched.
    let mut cold = r.job(&hgl_ai_proto::build::new_build_id(), &second);
    cold.base = Some("main".into());
    cold.issue = 1;
    cold.cold = true;
    cold.v = hgl_ai_proto::build::COLD_BUILD_VERSION;
    send_pr(&r, &cold).await;
    let receipt = r.receipt(&cold.id).await;
    assert_eq!(receipt.status, BuildStatus::Pass, "{receipt:?}");
    assert_eq!(receipt.slot, Some(SlotUse::Cold), "{receipt:?}");
    let log = std::fs::read_to_string(logs.join(&cold.id).join("compile.log")).unwrap();
    for compiled in ["Compiling cache-dep", "Compiling other"] {
        assert!(log.contains(compiled), "{compiled}: {log}");
    }
    assert_eq!(checkouts(), std::slice::from_ref(src));
    assert_eq!(mtime(src), untouched, "the warm slot was not touched");

    // Another change starts from nothing of the first's.
    let log = build(&other, 2, SlotUse::Cold).await;
    assert!(
        !log.contains("Fresh"),
        "reused another change's intermediates: {log}"
    );
    assert_eq!(checkouts().len(), 2);

    // The hub knows which builder holds each change's slot.
    let watchdog = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let held = r
                .bus
                .builders()
                .await
                .unwrap()
                .into_iter()
                .find(|b| b.label == "lab1")
                .map(|b| b.change_slots)
                .unwrap_or_default();
            let mut changes: Vec<_> = held.iter().map(|s| s.change.as_str()).collect();
            changes.sort();
            if changes == ["pr/1", "pr/2"] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    watchdog.await.expect("the builder record lists both slots");
    // The lane's job directories are its generation's (BUILD-19).
    let builder = r.root.join("work/builder");
    let generation = std::fs::read_to_string(builder.join("generation"))
        .map_or_else(|_| "1".to_owned(), |n| n.trim().to_owned());
    let jobs = builder.join(format!("jobs.{generation}"));
    assert!(
        std::fs::read_dir(jobs).is_ok_and(|mut entries| entries.next().is_none()),
        "slot-backed jobs never used jobs/, and the explicit cold job was cleaned up"
    );
    r.stop().await;
}

/// An origin whose `main` tracks `lib/a.txt`, and a local executor with a build slot.
struct SlotWorld {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    url: String,
    seed: PathBuf,
    ex: hgl_ai_build::exec::local::Local,
    slot: PathBuf,
    main: String,
}

impl SlotWorld {
    fn new() -> SlotWorld {
        let tmp = tempfile::Builder::new().prefix("hsl").tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let bare = root.join("origin.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
        git(&root, &["clone", "--quiet", bare.to_str().unwrap(), "seed"]);
        let seed = root.join("seed");
        git(&seed, &["checkout", "--quiet", "-b", "main"]);
        std::fs::create_dir_all(seed.join("lib")).unwrap();
        std::fs::write(seed.join("lib/a.txt"), "a\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "--quiet", "-m", "main"]);
        git(&seed, &["push", "--quiet", "origin", "main"]);
        let main = git(&seed, &["rev-parse", "HEAD"]);
        let ex = hgl_ai_build::exec::local::Local::new(
            root.join("builder"),
            Default::default(),
            hgl_ai_tree::Git::default(),
        );
        let slot = root.join("builder/cargo-cache/linux/cache-test-1");
        SlotWorld {
            url: bare.display().to_string(),
            _tmp: tmp,
            root,
            seed,
            ex,
            slot,
            main,
        }
    }

    fn prepare(
        &self,
        head: &str,
    ) -> Result<hgl_ai_build::exec::Workspace, hgl_ai_build::exec::Prep> {
        use hgl_ai_build::exec::Executor;
        let ws = self.ex.prepare(&hgl_ai_build::exec::Checkout {
            author: hgl_ai_config::install::InstallProfile::legacy()
                .builder_git
                .clone(),
            train_base: Vec::new(),
            id: hgl_ai_proto::build::new_build_id(),
            repo: "demo".into(),
            url: self.url.clone(),
            head: head.into(),
            base: Some("main".into()),
            issue: 1,
            shell: false,
            slot: Some(self.slot.display().to_string()),
            worktree: None,
        })?;
        self.ex.cleanup(&ws).unwrap();
        Ok(ws)
    }

    /// A repository at `dir` whose configuration would touch the returned marker if
    /// the builder ran git in it.
    fn plant(&self, dir: &Path) -> PathBuf {
        let marker = self.root.join("planted");
        let hook = self.root.join("fsmonitor.sh");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        git(dir, &["init", "--quiet"]);
        git(dir, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
        marker
    }
}

/// r16's P1 on #1153: a `.git` a step leaves in a tracked directory survives `clean`,
/// and a later head can make that directory a submodule, which git would then run in.
/// A slot whose next commits have submodules is checked out again.
#[test]
fn a_slot_whose_next_head_has_submodules_is_checked_out_again() {
    let w = SlotWorld::new();
    w.prepare(&w.main).unwrap();
    let planted = w.slot.join("src/lib");
    let marker = w.plant(&planted);

    // The change's next head turns `lib` into a submodule.
    let sub = w.root.join("sub.git");
    git(
        &w.root,
        &["init", "--quiet", "--bare", "-b", "main", "sub.git"],
    );
    git(&w.root, &["clone", "--quiet", sub.to_str().unwrap(), "sub"]);
    let sub_seed = w.root.join("sub");
    std::fs::write(sub_seed.join("b.txt"), "b\n").unwrap();
    git(&sub_seed, &["add", "."]);
    git(&sub_seed, &["commit", "--quiet", "-m", "sub"]);
    git(&sub_seed, &["push", "--quiet", "origin", "HEAD:main"]);
    git(&w.seed, &["checkout", "--quiet", "-b", "change"]);
    git(&w.seed, &["rm", "-r", "--quiet", "lib"]);
    git(
        &w.seed,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            sub.to_str().unwrap(),
            "lib",
        ],
    );
    git(&w.seed, &["commit", "--quiet", "-m", "submodule"]);
    git(&w.seed, &["push", "--quiet", "origin", "change"]);
    let head = git(&w.seed, &["rev-parse", "HEAD"]);
    // The submodule's own fetch may be refused (`protocol.file.allow`): what matters
    // is that the planted repository is gone before any git could run in it.
    let _ = w.prepare(&head);
    let config = std::fs::read_to_string(planted.join(".git/config")).unwrap_or_default();
    assert!(
        !config.contains("fsmonitor"),
        "the planted repository stayed"
    );
    assert!(
        !marker.exists(),
        "ran the planted repository's configuration"
    );
}

/// r16's P2 on #1153: a step can replace the slot's checkout with a link to another
/// work tree. The builder never updates through the link: it checks out again.
#[test]
fn a_slot_checkout_replaced_by_a_link_is_checked_out_again() {
    let w = SlotWorld::new();
    w.prepare(&w.main).unwrap();
    let victim = w.root.join("victim");
    git(&w.root, &["clone", "--quiet", &w.url, "victim"]);
    std::fs::write(victim.join("keep.txt"), "mine\n").unwrap();
    std::fs::write(victim.join("lib/a.txt"), "edited\n").unwrap();
    let src = w.slot.join("src");
    std::fs::remove_dir_all(&src).unwrap();
    std::os::unix::fs::symlink(&victim, &src).unwrap();

    w.prepare(&w.main).unwrap();
    assert!(
        victim.join(".git").is_dir(),
        "the victim's repository is kept"
    );
    assert_eq!(
        std::fs::read_to_string(victim.join("lib/a.txt")).unwrap(),
        "edited\n"
    );
    assert!(victim.join("keep.txt").is_file());
    assert!(
        std::fs::symlink_metadata(&src).unwrap().is_dir(),
        "the slot has its own checkout again"
    );
    assert!(src.join("lib/a.txt").is_file());
}

/// A gate build of `head` merged onto `main` for pull request 7.
fn gate_job(r: &Rig, id: &str, head: &str, name: &str) -> BuildJob {
    let mut j = r.job(id, head);
    j.base = Some(r.heads[0].clone());
    j.issue = 7;
    j.verdict = Some(name.into());
    j
}

async fn send_pr(r: &Rig, j: &BuildJob) {
    let mut n = Note::new(
        Seat::new("w1").unwrap(),
        Seat::new("builder-lab1").unwrap(),
        Kind::Build,
        serde_json::to_string(j).unwrap(),
    );
    n.repo = Some(j.repo.clone());
    n.head = Some(j.head.clone());
    n.base = j.base.clone();
    n.issue = j.issue;
    r.bus.send(&n).await.unwrap();
}

fn mine() -> &'static str {
    hgl_ai_proto::build::Platform::current().unwrap().as_str()
}

async fn recipe_rev(r: &Rig) -> u64 {
    store::recipe_get(&r.bus, "demo", None)
        .await
        .unwrap()
        .unwrap()
        .revision
}

/// The verdict key of `head` on `main` under the current recipe, and its value.
async fn verdict(r: &Rig, head: &str, main: &str) -> (String, Option<String>) {
    let rev = recipe_rev(r).await;
    let key = hgl_ai_proto::build::verdict_key("demo", 7, mine(), head, main, rev);
    let v = r.bus.state_get(&key).await.unwrap().map(|e| e.value);
    (key, v)
}

/// hgl-ai#1066: with a warm slot already present, an explicit cold gate build starts
/// from scratch and its verdict sits beside, never in place of, the warm verdict.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_explicit_cold_gate_verdict_sits_beside_the_warm_one() {
    let Some(r) = Rig::start().await else { return };
    let (head, main) = (&r.heads[1], &r.heads[0]);
    let mut prepare = r.job(&hgl_ai_proto::build::new_build_id(), head);
    prepare.base = Some(main.clone());
    prepare.issue = 7;
    send_pr(&r, &prepare).await;
    assert_eq!(r.receipt(&prepare.id).await.status, BuildStatus::Pass);

    let warm_job = gate_job(&r, &hgl_ai_proto::build::new_build_id(), head, mine());
    send_pr(&r, &warm_job).await;
    let warm = r.receipt(&warm_job.id).await;
    assert_eq!(warm.status, BuildStatus::Pass, "{warm:?}");
    assert_eq!(warm.slot, Some(SlotUse::Warm), "{warm:?}");

    let mut cold_job = gate_job(&r, &hgl_ai_proto::build::new_build_id(), head, mine());
    cold_job.cold = true;
    cold_job.v = hgl_ai_proto::build::COLD_BUILD_VERSION;
    send_pr(&r, &cold_job).await;
    let cold = r.receipt(&cold_job.id).await;
    assert_eq!(cold.status, BuildStatus::Pass, "{cold:?}");
    assert_eq!(cold.slot, Some(SlotUse::Cold), "{cold:?}");

    let rev = recipe_rev(&r).await;
    let warm_key = hgl_ai_proto::build::verdict_key("demo", 7, mine(), head, main, rev);
    let cold_key = hgl_ai_proto::build::cold_verdict_key("demo", 7, mine(), head, main, rev);
    assert_ne!(warm_key, cold_key);
    for (key, id) in [(warm_key, &warm_job.id), (cold_key, &cold_job.id)] {
        let value = r.bus.verdict_get(&key).await.unwrap().unwrap();
        let verdict = hgl_ai_proto::build::VerdictValue::parse(&value.value).unwrap();
        assert_eq!(verdict.word, hgl_ai_proto::build::VerdictWord::Pass);
        assert_eq!(verdict.id.as_deref(), Some(id.as_str()));
    }
    let expected = hgl_ai_proto::build::ChangeSlot::of("demo", 7, head);
    assert!(
        r.lane.record().change_slots.contains(&expected),
        "the lane kept the warm slot after the cold build"
    );
    // Job receipts and heartbeats run independently (hgl-ai#1993): wait for a fresh
    // post-receipt advertisement on `HGL_HOSTS/builder.lab1` so neither an unadvertised
    // startup nor a stale pre-cold record can be observed.
    let key = hgl_ai_proto::build::builder_key("lab1");
    let client = async_nats::ConnectOptions::with_token(r._nats.token().to_string())
        .connect(r._nats.url())
        .await
        .unwrap();
    let kv = async_nats::jetstream::new(client)
        .get_key_value(hgl_ai_proto::KV_HOSTS)
        .await
        .unwrap();
    let after_cold_rev = kv.entry(&key).await.unwrap().map_or(0, |e| e.revision);
    let mut fresh = KeyWatch(
        kv.watch_from_revision(&key, after_cold_rev + 1)
            .await
            .unwrap(),
    );
    // The heartbeat task runs sequentially and builds `lane.record()` before awaiting
    // `builder_put`, so at most one in-flight put can have sampled before `after_cold_rev`
    // was read. The second put after `after_cold_rev` is guaranteed to have sampled
    // strictly after the cold receipt arrived.
    let mut puts = 0usize;
    let advertised = fresh
        .until(
            "builder lab1 did not publish a post-cold advertisement",
            |v| {
                let rec: BuilderRecord = serde_json::from_slice(v).unwrap();
                puts += 1;
                (puts >= 2).then_some(rec)
            },
        )
        .await;
    assert_eq!(advertised.label, "lab1");
    assert!(
        advertised.change_slots.contains(&expected),
        "the cold build preserved the warm slot"
    );
    let held = r.bus.builders().await.unwrap();
    let listed = held
        .iter()
        .find(|b| b.label == "lab1")
        .expect("lab1 is listed after its post-cold advertisement");
    assert!(
        listed.change_slots.contains(&expected),
        "the cold build preserved the warm slot"
    );
}

/// A proposed recipe removes the required check and claims success. Only an exact
/// admin import can select the new step. The gate still judges the active recipe.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_import_runs_at_its_revision_and_cannot_replace_gate_checks() {
    let Some(r) = Rig::start().await else { return };
    let seed = r.root.join("seed");
    git(&seed, &["checkout", "-qb", "proposed", &r.heads[0]]);
    std::fs::create_dir(seed.join("recipes")).unwrap();
    let proposed = "repo='demo'\n[[step]]\nname='new-step'\nrun='true'\n";
    std::fs::write(seed.join("recipes/demo.toml"), proposed).unwrap();
    git(&seed, &["add", "recipes"]);
    git(&seed, &["commit", "-qm", "propose new step"]);
    git(&seed, &["push", "-q", "origin", "proposed"]);
    let head = git(&seed, &["rev-parse", "HEAD"]);
    let base = &r.heads[1];
    let active_recipe = "repo='demo'\n[[step]]\nname='required'\nrun='exit 7'\n";
    let (_, active) = store::recipe_put(&r.bus, active_recipe, None)
        .await
        .unwrap();
    let review_recipe = proposed.replace("true", "git rev-parse HEAD HEAD^{tree}; exit 17");
    // Concurrent imports to the same review key must each remain addressable.
    let (importer, other_importer) = (Seat::new("w1").unwrap(), Seat::new("controller").unwrap());
    let (failing, passing) = tokio::join!(
        store::recipe_import(&r.bus, &review_recipe, None, Some(&importer)),
        store::recipe_import(&r.bus, proposed, None, Some(&other_importer))
    );
    let (_, review) = failing.unwrap();
    let (_, other) = passing.unwrap();
    assert_ne!(review, other);
    // Each revision records its own importing seat, in the same hub write (hgl-ai#866).
    for (rev, seat, text) in [
        (review, "w1", review_recipe.as_str()),
        (other, "controller", proposed),
    ] {
        let stored = store::recipe_get(&r.bus, "demo", Some(rev))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(store::imported_by(&stored.text), Some(seat));
        assert_eq!(stored.text, format!("# imported-by: {seat}\n{text}"));
    }
    // A seat-writable run key can hold recipe-shaped bytes but cannot authorize them.
    let untrusted = r
        .bus
        .build_put("run.untrusted", proposed.as_bytes())
        .await
        .unwrap();
    assert!(
        store::recipe_get(&r.bus, "demo", Some(untrusted))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(recipe_rev(&r).await, active);
    let mut job = r.job(&hgl_ai_proto::build::new_build_id(), &head);
    job.issue = 7;
    job.base = Some(base.clone());
    job.steps = Some(vec!["new-step".into()]);
    send_pr(&r, &job).await;
    let unavailable = r.receipt(&job.id).await;
    assert_eq!(unavailable.status, BuildStatus::NotRun);
    assert_eq!(unavailable.not_run_cause, Some(NotRunCause::InvalidRequest));
    let reason = unavailable.reason.unwrap();
    assert!(reason.contains("not in the imported recipe"), "{reason}");
    assert!(
        reason.contains(&format!("hgl-ai build recipe show demo --rev {active}")),
        "{reason}"
    );
    assert!(reason.contains("required"), "{reason}");

    let mut pinned = r.job(&hgl_ai_proto::build::new_build_id(), &head);
    pinned.issue = 7;
    pinned.base = job.base;
    pinned.steps = job.steps;
    pinned.recipe_rev = Some(review);
    send_pr(&r, &pinned).await;
    let s = r.receipt(&pinned.id).await;
    assert_eq!(s.status, BuildStatus::Fail);
    assert_eq!(s.recipe_rev, Some(review));
    assert_eq!(s.head.as_deref(), Some(head.as_str()));
    assert_eq!(s.base_sha.as_ref(), Some(base));
    let log = r
        .root
        .join("work/builder/logs/lab1")
        .join(&pinned.id)
        .join("new-step.log");
    let checkout = std::fs::read_to_string(log).unwrap();
    let (commit, tree) = checkout.trim().split_once('\n').unwrap();
    assert_eq!(s.checkout_sha.as_deref(), Some(commit));
    assert_ne!(commit, head);
    assert_eq!(s.tree.as_deref(), Some(tree));
    assert_ne!(tree, git(&seed, &["rev-parse", "HEAD^{tree}"]));
    assert_ne!(
        tree,
        git(&seed, &["rev-parse", &format!("{base}^{{tree}}")])
    );
    assert_eq!(s.steps.len(), 1);
    assert_eq!(s.steps[0].name, "new-step");
    assert_eq!(s.steps[0].exit, Some(17));
    let (key, legacy) = verdict(&r, &head, base).await;
    assert!(legacy.is_none() && r.bus.verdict_get(&key).await.unwrap().is_none());

    let mut gate = gate_job(&r, &hgl_ai_proto::build::new_build_id(), &head, mine());
    gate.base = Some(base.clone());
    send_pr(&r, &gate).await;
    let s = r.receipt(&gate.id).await;
    assert_eq!(s.recipe_rev, Some(active));
    assert_eq!(s.status, BuildStatus::Fail);
    assert_eq!(s.steps[0].name, "required");
    assert_eq!(s.steps[0].exit, Some(7));
    assert_eq!(s.tree.as_deref(), Some(tree));
    let stored = r.bus.verdict_get(&key).await.unwrap().unwrap().value;
    assert_eq!(r.bus.state_get(&key).await.unwrap().unwrap().value, stored);
    let verdict = hgl_ai_proto::build::VerdictValue::parse(&stored).unwrap();
    assert_eq!(verdict.word, hgl_ai_proto::build::VerdictWord::Fail);
    assert_eq!(verdict.tree.as_deref(), Some(tree));
    r.stop().await;
}

/// hgl-ai#6: a builder writes only its own platform's verdict, in the key of the head, the
/// main it merged onto and the recipe it ran; a verdict for another platform is refused
/// before anything runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gate_build_writes_its_own_platforms_verdict() {
    let Some(r) = Rig::start().await else { return };
    let other = if mine() == "windows" {
        "linux"
    } else {
        "windows"
    };
    let foreign = gate_job(&r, "20261127-120000-aaaaaa", &r.heads[1], other);
    send_pr(&r, &foreign).await;
    let ok = gate_job(&r, "20261127-120000-bbbbbb", &r.heads[1], mine());
    send_pr(&r, &ok).await;
    let s = r.receipt(&ok.id).await;
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(s.base_sha.as_deref(), Some(r.heads[0].as_str()));
    let tree = git(&r.root.join("seed"), &["rev-parse", "HEAD^{tree}"]);
    assert_eq!(s.tree.as_ref(), Some(&tree));
    let (_, v) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    assert_eq!(
        v.clone().unwrap(),
        format!(
            "{} {} pass {} lab1 r{}@{} tree={tree}",
            r.heads[1],
            r.heads[0],
            ok.id,
            s.recipe_rev.unwrap(),
            r.last_seq("builder-lab1").await.unwrap()
        )
    );
    let keys = r.bus.state_keys("verdict.demo.7.").await.unwrap();
    assert_eq!(
        r.bus.verdict_get(&keys[0]).await.unwrap().unwrap().value,
        v.unwrap()
    );
    assert_eq!(keys.len(), 1, "no verdict for another platform: {keys:?}");
    assert!(store::run_get(&r.bus, &foreign.id).await.unwrap().is_none());
    r.stop().await;
}

/// Even a pre-#2064 gate envelope stops after the first failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gate_failure_skips_dependent_and_independent_steps() {
    use hgl_ai_proto::build::{StepStatus, VerdictValue, VerdictWord};

    let Some(r) = Rig::start().await else { return };
    let recipe = r#"
repo = "demo"
[[step]]
name = "break"
run = "false"
memcap_gb = 1
time = "2m"
[[step]]
name = "dependent"
run = "true"
needs = ["step:break"]
memcap_gb = 1
time = "2m"
[[step]]
name = "independent"
run = "true"
memcap_gb = 1
time = "2m"
"#;
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let mut job = gate_job(
        &r,
        &hgl_ai_proto::build::new_build_id(),
        &r.heads[1],
        mine(),
    );
    job.keep_going = true;
    send_pr(&r, &job).await;
    let s = r.receipt(&job.id).await;
    assert_eq!(s.status, BuildStatus::Fail, "{s:?}");
    let step = |name: &str| s.steps.iter().find(|x| x.name == name).unwrap();
    assert_eq!(step("break").status, StepStatus::Fail);
    assert_eq!(step("break").exit, Some(1));
    assert!(step("break").start_offset_ms.is_some());
    for name in ["dependent", "independent"] {
        assert!(step(name).start_offset_ms.is_none());
        assert_eq!(step(name).status, StepStatus::Skipped);
        assert_eq!(step(name).reason.as_deref(), Some("earlier failure"));
        assert_eq!(step(name).exit, None);
    }
    let text = hgl_ai_build::summary::render(&s);
    assert!(
        text.contains("steps: 0 passed, 1 failed, 2 skipped"),
        "{text}"
    );
    assert!(text.contains("earlier failure"), "{text}");
    let (_, v) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    let v = VerdictValue::parse(&v.unwrap()).unwrap();
    assert_eq!(v.word, VerdictWord::Fail);
    r.stop().await;
}

/// hgl-ai#1073: a full gate build runs a step whose paths the change does not touch and
/// writes its pass, marked `scope=full`, in the full key. The gate build of the same pair
/// leaves that step out by path, and its pass is not full.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_verdict_runs_a_step_the_change_does_not_touch() {
    use hgl_ai_proto::build::{
        StepSelection, StepStatus, VerdictValue, VerdictWord, full_verdict_key, new_build_id,
    };

    let Some(r) = Rig::start().await else { return };
    // The change from heads[0] to heads[1] touches only f.txt.
    let recipe = r#"
repo = "demo"
[[step]]
name = "check"
run = "test -f f.txt"
memcap_gb = 1
time = "2m"
[[step]]
name = "integration"
run = "true"
paths = ["other/**"]
memcap_gb = 1
time = "2m"
"#;
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let rev = recipe_rev(&r).await;

    let by_path = gate_job(&r, &new_build_id(), &r.heads[1], mine());
    send_pr(&r, &by_path).await;
    let s = r.receipt(&by_path.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let it = s.steps.iter().find(|x| x.name == "integration").unwrap();
    assert_eq!(it.status, StepStatus::Skipped);
    assert_eq!(it.selection, Some(StepSelection::Unrelated));
    let (_, v) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    let v = VerdictValue::parse(&v.unwrap()).unwrap();
    assert_eq!(v.word, VerdictWord::Pass);
    assert!(!v.full, "a pass chosen by path is never full: {v:?}");
    assert_eq!(v.reason.as_deref(), Some("skipped: integration"));

    let mut full = gate_job(&r, &new_build_id(), &r.heads[1], mine());
    full.full = true;
    send_pr(&r, &full).await;
    let s = r.receipt(&full.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let it = s.steps.iter().find(|x| x.name == "integration").unwrap();
    assert_eq!(it.status, StepStatus::Pass);
    assert_eq!(it.selection, Some(StepSelection::Full));
    let key = full_verdict_key("demo", 7, mine(), &r.heads[1], &r.heads[0], rev);
    let text = r.bus.verdict_get(&key).await.unwrap().unwrap().value;
    let v = VerdictValue::parse(&text).unwrap();
    assert_eq!(v.word, VerdictWord::Pass, "{text}");
    assert!(v.full && v.reason.is_none(), "{text}");
    assert_eq!(v.id.as_ref(), Some(&full.id));
    assert_eq!(r.bus.state_get(&key).await.unwrap().unwrap().value, text);
    // The path-chosen verdict stays as it was.
    let (_, kept) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    assert_eq!(
        VerdictValue::parse(&kept.unwrap()).unwrap().id.as_ref(),
        Some(&by_path.id)
    );
    r.stop().await;
}

/// hgl-ai#1698: an iteration build of a pull request (no verdict) chooses its steps by
/// path, and gives a matched step that asks its changed paths; it writes no verdict. One
/// naming its steps runs them all, and the gate build of the same pair runs the asking
/// step without them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_iteration_build_chooses_by_path_and_the_gate_build_does_not_narrow() {
    use hgl_ai_proto::build::{StepSelection, StepStatus, VerdictValue, VerdictWord, new_build_id};

    let Some(r) = Rig::start().await else { return };
    // The change from heads[0] to heads[1] touches only f.txt. The `test` step prints the
    // changed paths it was given, or `all`.
    let recipe = r#"
repo = "demo"
[[step]]
name = "test"
run = 'echo "given: ${HGL_AI_CHANGED_PATHS:-all} of ${HGL_AI_CHANGED_ALL:-all}"; test -f f.txt'
paths = ["*.txt"]
env = { HGL_AI_TEST_SELECT = "changed-paths" }
memcap_gb = 1
time = "2m"
[[step]]
name = "integration"
run = "true"
paths = ["other/**"]
memcap_gb = 1
time = "2m"
"#;
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let logs = r.root.join("work/builder/logs/lab1");
    let given = |s: &hgl_ai_proto::build::Summary| {
        let step = s.steps.iter().find(|x| x.name == "test").unwrap();
        let log = std::fs::read_to_string(logs.join(&s.id).join("test.log")).unwrap();
        (
            step.changed_paths,
            log.lines().next().unwrap_or_default().to_owned(),
        )
    };

    let mut iteration = gate_job(&r, &new_build_id(), &r.heads[1], mine());
    iteration.verdict = None;
    send_pr(&r, &iteration).await;
    let s = r.receipt(&iteration.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let it = s.steps.iter().find(|x| x.name == "integration").unwrap();
    assert_eq!(it.status, StepStatus::Skipped);
    assert_eq!(it.selection, Some(StepSelection::Unrelated));
    assert_eq!(given(&s), (Some(1), "given: f.txt of f.txt".to_owned()));
    assert!(s.narrowed() && !s.ran_full());
    assert_eq!(verdict(&r, &r.heads[1], &r.heads[0]).await.1, None);

    let mut named = gate_job(&r, &new_build_id(), &r.heads[1], mine());
    named.verdict = None;
    named.steps = Some(vec!["test".into(), "integration".into()]);
    send_pr(&r, &named).await;
    let s = r.receipt(&named.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let it = s.steps.iter().find(|x| x.name == "integration").unwrap();
    assert_eq!(it.status, StepStatus::Pass);
    assert_eq!(given(&s), (None, "given: all of all".to_owned()));

    let gate = gate_job(&r, &new_build_id(), &r.heads[1], mine());
    send_pr(&r, &gate).await;
    let s = r.receipt(&gate.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    assert_eq!(given(&s), (None, "given: all of all".to_owned()));
    let (_, v) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    let v = VerdictValue::parse(&v.unwrap()).unwrap();
    assert_eq!(v.word, VerdictWord::Pass);
    assert_eq!(v.id.as_ref(), Some(&gate.id));
    r.stop().await;
}

/// hgl-ai#1385: a step with `on = ["main", "release"]` is skipped as main/release only on
/// PR gate builds (including `full = true`), while a full PR gate build still records
/// `scope=full`, and a main build (no PR head/base/verdict) selects and runs the step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pr_gate_builds_skip_main_release_only_steps_while_main_runs_them() {
    use hgl_ai_proto::build::{
        StepSelection, StepStatus, TriggerSkip, VerdictValue, VerdictWord, full_verdict_key,
        new_build_id,
    };

    let Some(r) = Rig::start().await else { return };
    let recipe = r#"
repo = "demo"
[[step]]
name = "check"
run = "test -f f.txt"
memcap_gb = 1
time = "2m"
[[step]]
name = "package-musl"
run = "test -f f.txt"
on = ["main", "release"]
paths = ["f.txt"]
memcap_gb = 1
time = "2m"
"#;
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let rev = recipe_rev(&r).await;

    // Ordinary PR gate build (even though paths = ["f.txt"] matches): skipped as main/release only.
    let pr = gate_job(&r, &new_build_id(), &r.heads[1], mine());
    send_pr(&r, &pr).await;
    let s = r.receipt(&pr.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let musl = s.steps.iter().find(|x| x.name == "package-musl").unwrap();
    assert_eq!(musl.status, StepStatus::Skipped);
    assert_eq!(musl.selection, None);
    assert_eq!(musl.trigger_skip, Some(TriggerSkip::MainReleaseOnly));
    assert!(hgl_ai_build::summary::render(&s).contains("(main/release only)"));

    // Full PR gate build: still skips package-musl, while recording scope=full.
    let mut full_pr = gate_job(&r, &new_build_id(), &r.heads[1], mine());
    full_pr.full = true;
    send_pr(&r, &full_pr).await;
    let s = r.receipt(&full_pr.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let musl = s.steps.iter().find(|x| x.name == "package-musl").unwrap();
    assert_eq!(musl.status, StepStatus::Skipped);
    assert_eq!(musl.selection, None);
    assert_eq!(musl.trigger_skip, Some(TriggerSkip::MainReleaseOnly));
    assert!(
        s.ran_full(),
        "main/release-only skip does not void full PR scope"
    );
    let key = full_verdict_key("demo", 7, mine(), &r.heads[1], &r.heads[0], rev);
    let text = r.bus.verdict_get(&key).await.unwrap().unwrap().value;
    let v = VerdictValue::parse(&text).unwrap();
    assert_eq!(v.word, VerdictWord::Pass, "{text}");
    assert!(v.full, "expected scope=full on full PR verdict: {text}");

    // Main build (no PR issue, no base, no verdict): runs package-musl.
    let mut main_job = r.job(&new_build_id(), &r.heads[0]);
    main_job.issue = 0;
    main_job.base = None;
    main_job.verdict = None;
    r.send(&main_job).await;
    let s = r.receipt(&main_job.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let musl = s.steps.iter().find(|x| x.name == "package-musl").unwrap();
    assert_eq!(musl.status, StepStatus::Pass);
    assert_eq!(musl.selection, Some(StepSelection::Full));

    r.stop().await;
}

/// r1 on #56: build ids order nothing. A seat's bogus build, or one stamped in the future,
/// for another pair writes another key; one for the same pair finds its `pass` final; two
/// builds asked in the same second each keep their own; `running` is bounded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_other_build_displaces_a_judged_verdict() {
    let Some(r) = Rig::start().await else { return };
    // The step fails once `flag` exists: the same pair, built again, would fail.
    let flag = r.root.join("flag");
    let recipe = format!(
        "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"sleep 1 && test ! -e '{}' && test -f f.txt\"\nmemcap_gb = 1\ntime = \"2m\"\n",
        flag.display()
    );
    store::recipe_put(&r.bus, &recipe, None).await.unwrap();
    let honest = gate_job(
        &r,
        &hgl_ai_proto::build::new_build_id(),
        &r.heads[1],
        mine(),
    );
    // While it builds: `running`, bounded by the step's limit and the margin. Each value
    // written from before the send is judged, so a `running` that `pass` soon replaces
    // is still seen (hgl-ai#1939).
    let (key, _) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    let mut verdicts = r.watch(hgl_ai_proto::KV_STATE, &key).await;
    send_pr(&r, &honest).await;
    let running = verdicts
        .until("no running verdict", |value| {
            let v = std::str::from_utf8(value).unwrap();
            let p = hgl_ai_proto::build::VerdictValue::parse(v).unwrap();
            assert!(
                p.word != hgl_ai_proto::build::VerdictWord::Pass,
                "the build passed with no running verdict"
            );
            (p.word == hgl_ai_proto::build::VerdictWord::Running).then_some(p)
        })
        .await;
    assert_eq!(running.recipe, Some(recipe_rev(&r).await));
    let until = running.until.unwrap();
    let lo = hgl_ai_proto::utc_stamp(chrono::Utc::now() + chrono::Duration::minutes(16));
    let hi = hgl_ai_proto::utc_stamp(chrono::Utc::now() + chrono::Duration::minutes(18));
    assert!(until > lo && until <= hi, "{until}");
    assert_eq!(r.receipt(&honest.id).await.status, BuildStatus::Pass);
    let (key, pass) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    let pass = pass.unwrap();
    assert!(pass.contains(" pass "), "{pass}");
    // From now on the same pair would fail.
    std::fs::write(&flag, "x").unwrap();
    // A seat's build of a bogus head and base, stamped hours ahead: another key.
    let ahead = (chrono::Utc::now() + chrono::Duration::hours(3))
        .format("%Y%m%d-%H%M%S-ffffff")
        .to_string();
    let mut bogus = gate_job(&r, &ahead, &"0".repeat(40), mine());
    bogus.base = Some("0".repeat(40));
    send_pr(&r, &bogus).await;
    assert_eq!(r.receipt(&bogus.id).await.status, BuildStatus::NotRun);
    // The same pair from the future: the builder finds the final verdict before running.
    let ahead2 = (chrono::Utc::now() + chrono::Duration::hours(3))
        .format("%Y%m%d-%H%M%S-eeeeee")
        .to_string();
    let again = gate_job(&r, &ahead2, &r.heads[1], mine());
    send_pr(&r, &again).await;
    let summary = r.receipt(&again.id).await;
    assert_eq!(summary.status, BuildStatus::NotRun);
    assert_eq!(
        summary.reason.as_deref(),
        Some("gate verdict already recorded")
    );
    assert!(summary.steps.is_empty());
    assert_eq!(
        r.bus.state_get(&key).await.unwrap().unwrap().value,
        pass,
        "the pass stands"
    );
    // A final value already in the new bucket must win over a stale legacy value.
    let running = format!(
        "{} {} running 20261127-150000-aaaaaa lab1 r{} until=20990101-000000",
        r.heads[1],
        r.heads[0],
        recipe_rev(&r).await
    );
    r.bus.state_put(&key, &running).await.unwrap();
    assert!(
        !store::verdict_put(&r.bus, &again, &summary, None)
            .await
            .unwrap()
    );
    assert_eq!(r.bus.state_get(&key).await.unwrap().unwrap().value, pass);

    std::fs::remove_file(&flag).unwrap();
    // Two builds asked in the same second, for two pairs: each judged in its own key.
    let a = gate_job(&r, "20261127-150000-ffffff", &r.heads[0], mine());
    let mut b = gate_job(&r, "20261127-150000-000000", &r.heads[1], mine());
    b.base = Some(r.heads[1].clone());
    send_pr(&r, &a).await;
    send_pr(&r, &b).await;
    assert_eq!(r.receipt(&a.id).await.status, BuildStatus::Pass);
    assert_eq!(r.receipt(&b.id).await.status, BuildStatus::Pass);
    let (_, va) = verdict(&r, &r.heads[0], &r.heads[0]).await;
    let (_, vb) = verdict(&r, &r.heads[1], &r.heads[1]).await;
    assert!(va.unwrap().contains(&format!(" pass {} ", a.id)));
    assert!(vb.unwrap().contains(&format!(" pass {} ", b.id)));
    assert_eq!(r.bus.state_get(&key).await.unwrap().unwrap().value, pass);
    r.stop().await;
}

/// The controller on #56 (r3's P1): verdict keys go on facts, never on a note's word. A
/// seat's `closed` or `landed` for an open pull request leaves its `pass` and `fail`; the
/// same note for one GitHub reports ended purges that one's keys only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verdicts_are_purged_only_for_pull_requests_github_reports_ended() {
    let Some(r) = Rig::start_with(Opts {
        ended: Some(vec![9, 11]),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let open = gate_job(&r, "20261127-160000-aaaaaa", &r.heads[1], mine());
    send_pr(&r, &open).await;
    assert_eq!(r.receipt(&open.id).await.status, BuildStatus::Pass);
    let (_, pass) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    let pass = pass.unwrap();
    // A `fail` of the same pull request for another main.
    let rev = recipe_rev(&r).await;
    let fail_key =
        hgl_ai_proto::build::verdict_key("demo", 7, mine(), &r.heads[1], &r.heads[1], rev);
    let fail = format!(
        "{} {} fail 20261127-160000-bbbbbb lab1 r{rev} step check failed",
        r.heads[1], r.heads[1]
    );
    r.bus.state_put(&fail_key, &fail).await.unwrap();
    let mut ended = gate_job(&r, "20261127-160000-cccccc", &r.heads[1], mine());
    ended.issue = 9;
    send_pr(&r, &ended).await;
    assert_eq!(r.receipt(&ended.id).await.status, BuildStatus::Pass);
    assert_eq!(r.bus.state_keys("verdict.demo.9.").await.unwrap().len(), 1);
    let open_slot = "train.build.demo.7.linux";
    let closed_slot = "train.build.demo.9.linux";
    let merged_slot = "train.build.demo.11.linux";
    for slot in [open_slot, closed_slot, merged_slot] {
        r.bus.state_put(slot, "queued").await.unwrap();
    }
    // A seat's word: `closed` to the builder alone, `landed` to all, for the open one.
    let note = |kind: Kind, to: Seat, pr: u64| {
        let mut n = Note::new(Seat::new("w1").unwrap(), to, kind, format!("demo #{pr}"));
        n.repo = Some("demo".into());
        n.issue = pr;
        n
    };
    r.bus
        .send(&note(Kind::Closed, Seat::new("builder-lab1").unwrap(), 7))
        .await
        .unwrap();
    r.bus
        .send(&note(Kind::Landed, Seat::broadcast(), 7))
        .await
        .unwrap();
    // Then the ended one: purged once GitHub says so.
    r.bus
        .send(&note(Kind::Closed, Seat::new("builder-lab1").unwrap(), 9))
        .await
        .unwrap();
    r.bus
        .send(&note(Kind::Landed, Seat::broadcast(), 11))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !r
        .bus
        .state_keys("verdict.demo.9.")
        .await
        .unwrap()
        .is_empty()
    {
        assert!(
            Instant::now() < deadline,
            "the ended pull request's keys stayed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    while !r
        .bus
        .verdict_keys("verdict.demo.9.")
        .await
        .unwrap()
        .is_empty()
    {
        assert!(
            Instant::now() < deadline,
            "the ended pull request's new verdicts stayed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    while r.bus.state_exists(closed_slot).await.unwrap()
        || r.bus.state_exists(merged_slot).await.unwrap()
    {
        assert!(Instant::now() < deadline, "ended PR's request stayed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        r.bus.state_get(open_slot).await.unwrap().unwrap().value,
        "queued"
    );
    let (_, still) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    assert_eq!(
        still.as_deref(),
        Some(pass.as_str()),
        "the open one's pass stays"
    );
    assert_eq!(
        r.bus.state_get(&fail_key).await.unwrap().unwrap().value,
        fail
    );
    r.stop().await;
}

/// A candidate can close before admission or its first verdict. The sweep must find it
/// from a surviving slot, including after a partial purge or a missed end note.
#[tokio::test]
async fn sweep_purges_only_the_closed_candidates_train_requests() {
    let Some(r) = Rig::start().await else { return };
    let closed = [
        "train.build.demo.7.linux",
        "train.build.demo.7.macos",
        "train.build.demo.7.windows",
    ];
    let open = [
        "train.build.demo.7.fork.7.linux",
        "train.build.demo.70.linux",
    ];
    for slot in closed.into_iter().chain(open) {
        r.bus.state_put(slot, "queued").await.unwrap();
    }
    let now = chrono::Utc::now().timestamp();
    let age = 15 * 86_400;
    assert_eq!(
        store::verdicts_sweep(&r.bus, now + 16 * 86_400, age, None)
            .await
            .unwrap(),
        0
    );
    let unknown: store::PrEnded = Arc::new(|_, _| Box::pin(async { Err("unavailable".into()) }));
    assert_eq!(
        store::verdicts_sweep(&r.bus, now, age, Some(&unknown))
            .await
            .unwrap(),
        0
    );
    let other_verdict = "verdict.demo.7.fork.7.linux.0123456789abcdef01234567";
    r.bus.state_put(other_verdict, "pass").await.unwrap();
    r.bus.verdict_put(other_verdict, "pass").await.unwrap();
    let ended: store::PrEnded =
        Arc::new(|repo, pr| Box::pin(async move { Ok(repo == "demo" && pr == 7) }));
    // A previous cleanup stopped after deleting the first slot.
    r.bus.state_del(closed[0]).await.unwrap();
    assert_eq!(
        store::verdicts_sweep(&r.bus, now, age, Some(&ended))
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        store::verdicts_purge(&r.bus, &ended, "demo", 7)
            .await
            .unwrap(),
        Some(0)
    );
    assert_eq!(r.bus.state_keys("train.build.").await.unwrap(), open);
    assert!(r.bus.state_exists(other_verdict).await.unwrap());
    assert!(r.bus.verdict_get(other_verdict).await.unwrap().is_some());
    r.stop().await;
}

#[tokio::test]
async fn closure_check_keeps_a_train_request_replaced_during_cleanup() {
    let Some(r) = Rig::start().await else { return };
    let slot = "train.build.demo.7.macos";
    let revision = r.bus.state_put(slot, "first request").await.unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let reader = barrier.clone();
    let ended: store::PrEnded = Arc::new(move |_, _| {
        let reader = reader.clone();
        Box::pin(async move {
            reader.wait().await;
            reader.wait().await;
            Ok(true)
        })
    });
    let update = async {
        barrier.wait().await;
        r.bus
            .state_update(slot, "reopened request", revision)
            .await
            .unwrap();
        barrier.wait().await;
    };
    let (removed, ()) = tokio::join!(store::verdicts_purge(&r.bus, &ended, "demo", 7), update);
    assert_eq!(removed.unwrap(), Some(0));
    assert_eq!(
        r.bus.state_get(slot).await.unwrap().unwrap().value,
        "reopened request"
    );
    r.stop().await;
}

/// r3's P2: the sweep ages a key by the hub's write time, never by the requester's build
/// id. A gate build stamped in the year 2000 keeps its `fail`; the same key 16 days on by
/// the hub's clock goes; with GitHub's word, only ended pull requests' keys go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_ages_keys_by_the_hub_not_the_build_id() {
    let Some(r) = Rig::start().await else { return };
    let failing = "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"test -f nope.txt\"\nmemcap_gb = 1\ntime = \"2m\"\n";
    store::recipe_put(&r.bus, failing, None).await.unwrap();
    let old = gate_job(&r, "20000101-000000-aaaaaa", &r.heads[1], mine());
    send_pr(&r, &old).await;
    assert_eq!(r.receipt(&old.id).await.status, BuildStatus::Fail);
    let (key, v) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    let v = v.unwrap();
    assert!(v.contains(" fail 20000101-000000-aaaaaa "), "{v}");
    let now = chrono::Utc::now().timestamp();
    let day = 86_400;
    assert_eq!(
        store::verdicts_sweep(&r.bus, now, 15 * day, None)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        r.bus.state_get(&key).await.unwrap().unwrap().value,
        v,
        "kept"
    );
    // GitHub says #7 is open: kept; the sweep finds its pull request from the key.
    assert_eq!(
        store::verdict_pr(&key),
        Some(("demo".to_string(), 7)),
        "{key}"
    );
    assert_eq!(
        store::verdict_pr("verdict.hgl.core.12.mac.0123456789abcdef01234567"),
        Some(("hgl.core".to_string(), 12))
    );
    let open: store::PrEnded = std::sync::Arc::new(|_, _| Box::pin(async { Ok(false) }));
    assert_eq!(
        store::verdicts_sweep(&r.bus, now, 15 * day, Some(&open))
            .await
            .unwrap(),
        0
    );
    let unknown: store::PrEnded =
        std::sync::Arc::new(|_, _| Box::pin(async { Err("GitHub unreachable".to_string()) }));
    assert_eq!(
        store::verdicts_sweep(&r.bus, now, 15 * day, Some(&unknown))
            .await
            .unwrap(),
        0
    );
    assert!(r.bus.state_get(&key).await.unwrap().is_some());
    // Sixteen days on, by the hub's clock: swept.
    assert_eq!(
        store::verdicts_sweep(&r.bus, now + 16 * day, 15 * day, None)
            .await
            .unwrap(),
        2
    );
    assert!(r.bus.state_get(&key).await.unwrap().is_none());
    assert!(r.bus.verdict_get(&key).await.unwrap().is_none());
    // Within the age, a pull request GitHub reports ended: swept.
    r.bus.state_put(&key, &v).await.unwrap();
    let closed: store::PrEnded = std::sync::Arc::new(|_, pr| Box::pin(async move { Ok(pr == 7) }));
    assert_eq!(
        store::verdicts_sweep(&r.bus, now, 15 * day, Some(&closed))
            .await
            .unwrap(),
        1
    );
    assert!(r.bus.state_get(&key).await.unwrap().is_none());
    r.stop().await;
}

/// BUILD-16 (hgl-ai#775): a builder whose hub user may not write verdicts starts no lane.
/// The service ends with the probe's reason before it takes the label's lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_builder_without_a_builder_user_starts_no_lane() {
    let Some(mut r) = Rig::start_with(Opts {
        verdict_write_denial: Some("probe denied $KV.HGL_VERDICTS.>".into()),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let ended = tokio::time::timeout(Duration::from_secs(60), r.svc.take().unwrap())
        .await
        .expect("the service ends")
        .unwrap();
    match ended {
        Err(service::ServiceError::NoBuilderRole(reason)) => {
            assert_eq!(reason, "probe denied $KV.HGL_VERDICTS.>");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(r.bus.lock_get("builder.lab1").await.unwrap().is_none());
    r.stop().await;
}

/// Finding 1: an id that is not a build id (here a path out of the log directory).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_malformed_id_is_refused_and_writes_nothing() {
    let Some(r) = Rig::start().await else { return };
    let bad = r.job("../../../../escaped", &r.heads[0]);
    r.send(&bad).await;
    let ok = r.job("20261127-110000-aaaaaa", &r.heads[0]);
    r.send(&ok).await;
    assert_eq!(r.receipt(&ok.id).await.status, BuildStatus::Pass);
    assert!(
        !r.root.join("escaped").exists(),
        "nothing written outside the log directory"
    );
    r.stop().await;
}

/// A worktree job (hgl-ai#1321) for `head`, a commit of the seat's worktree that is on no
/// branch and not on origin, read from the git directory `source`.
fn worktree_job(r: &Rig, id: &str, head: &str, source: &Path) -> BuildJob {
    let mut j = r.job(id, head);
    j.v = hgl_ai_proto::build::WORKTREE_BUILD_VERSION;
    j.worktree = true;
    j.source = Some(source.display().to_string());
    j.issue = 7;
    j
}

/// A commit of `seat`'s worktree as it stands, made with a private index and on no ref.
fn snapshot(seat: &Path, index: &Path) -> String {
    let with_index = |args: &[&str]| {
        let o = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .env("GIT_INDEX_FILE", index)
            .current_dir(seat)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    with_index(&["read-tree", "HEAD"]);
    with_index(&["add", "-A"]);
    let tree = with_index(&["write-tree"]);
    git(
        seat,
        &[
            "commit-tree",
            &tree,
            "-p",
            "HEAD",
            "-m",
            "worktree snapshot",
        ],
    )
}

/// hgl-ai#1321: a builder builds a seat's worktree as it stands, from a commit origin
/// never saw. The summary says so and says how long the job queued, the builder's record
/// shows its queue time, and no verdict key is written. A worktree job that asks for a
/// verdict, or whose source is not a host path, never runs; the lane goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worktree_build_runs_an_unpushed_snapshot_and_gives_no_verdict() {
    let Some(r) = Rig::start().await else { return };
    // A source is a path without links: the temporary directory may sit behind one (macOS's
    // `/var`), which B2b's submission resolves before it sends the job.
    let root = r.root.canonicalize().unwrap();
    let seat = root.join("seat");
    git(
        &root,
        &[
            "clone",
            "--quiet",
            r.root.join("origin.git").to_str().unwrap(),
            "seat",
        ],
    );
    let source = seat.join(".git");
    let index = root.join("private-index");
    let before = git(&seat, &["for-each-ref"]);
    // The recipe's step needs f.txt: a snapshot that adds a file passes.
    std::fs::write(seat.join("added.txt"), "x\n").unwrap();
    let snap = snapshot(&seat, &index);
    let job = worktree_job(&r, "20261207-120000-aaaaaa", &snap, &source);
    send_pr(&r, &job).await;
    let s = r.receipt(&job.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{:?} {s:?}", s.reason);
    assert!(s.worktree && s.dirty, "{s:?}");
    assert_eq!(s.head.as_deref(), Some(snap.as_str()));
    assert_eq!(s.source_head, Some(git(&seat, &["rev-parse", "HEAD"])));
    assert_eq!(
        s.tree,
        Some(git(&seat, &["rev-parse", &format!("{snap}^{{tree}}")]))
    );
    assert!(s.queued_ms.is_some(), "queue time is measured: {s:?}");
    assert!(hgl_ai_build::summary::render(&s).contains("+worktree"));
    // The snapshot that drops the file the step needs fails: its tree is what was built.
    std::fs::remove_file(seat.join("f.txt")).unwrap();
    let broken = snapshot(&seat, &index);
    let job = worktree_job(&r, "20261207-120000-bbbbbb", &broken, &source);
    send_pr(&r, &job).await;
    let s = r.receipt(&job.id).await;
    assert_eq!((s.status, s.worktree), (BuildStatus::Fail, true), "{s:?}");
    // The builder's record carries what its recent jobs waited.
    let q = r.lane.record().queue.expect("queue time on the record");
    assert_eq!(q.jobs, 2, "{q:?}");
    assert!(q.max_ms >= q.last_ms && q.max_ms >= q.mean_ms, "{q:?}");
    assert_eq!(git(&seat, &["for-each-ref"]), before, "the seat's refs");
    // The seat's HEAD never moved, and no verdict of any pull request was written.
    assert!(r.bus.state_keys("verdict.").await.unwrap().is_empty());
    assert!(r.bus.verdict_keys("verdict.").await.unwrap().is_empty());

    // Refused before checkout: a verdict or a full build, a source that is no host path.
    let mut with_verdict = worktree_job(&r, "20261207-120000-cccccc", &snap, &source);
    with_verdict.verdict = Some(mine().into());
    with_verdict.base = Some(r.heads[0].clone());
    let mut full = worktree_job(&r, "20261207-120000-dddddd", &snap, &source);
    full.full = true;
    let escaped = worktree_job(
        &r,
        "20261207-120000-eeeeee",
        &snap,
        &root.join("a/../seat/.git"),
    );
    let mut option = worktree_job(&r, "20261207-120000-ffffff", &snap, &source);
    option.source = Some("--upload-pack=touch pwned".into());
    // An older builder's version: refused, not run as a pushed build of the same name.
    let mut old = worktree_job(&r, "20261207-120000-111111", &snap, &source);
    old.v = hgl_ai_proto::build::COLD_BUILD_VERSION;
    let mut refused = vec![&with_verdict, &full, &escaped, &option, &old];
    for j in &refused {
        send_pr(&r, j).await;
    }
    let ok = worktree_job(&r, "20261207-120000-222222", &snap, &source);
    send_pr(&r, &ok).await;
    assert_eq!(r.receipt(&ok.id).await.status, BuildStatus::Pass);
    for j in refused.drain(..) {
        assert!(
            store::run_get(&r.bus, &j.id).await.unwrap().is_none(),
            "{} was not run",
            j.id
        );
    }
    assert!(r.bus.verdict_keys("verdict.").await.unwrap().is_empty());
    assert!(!r.root.join("pwned").exists());

    // No verdict event either (the durable event stream): the passing and failing worktree
    // builds above published none. A pushed build after them does, which proves the stream
    // is read; its event is published after the builds before it, so no worktree event can
    // still be on its way when it shows.
    let pushed = r.job("20261207-120000-333333", &r.heads[1]);
    r.send(&pushed).await;
    assert_eq!(r.receipt(&pushed.id).await.status, BuildStatus::Pass);
    let verdict_events = || async {
        let rows = r
            .bus
            .history(
                hgl_ai_proto::STREAM_EVENTS,
                &hgl_ai_proto::EventKind::Verdict.subject(),
                chrono::DateTime::UNIX_EPOCH,
                100,
            )
            .await
            .unwrap();
        rows.into_iter()
            .map(|m| serde_json::from_slice::<hgl_ai_proto::Event>(&m.payload).unwrap())
            .filter_map(|e| e.progress)
            .collect::<Vec<_>>()
    };
    until("the pushed build's verdict event", || async {
        verdict_events().await.contains(&pushed.id)
    })
    .await;
    assert_eq!(verdict_events().await, std::slice::from_ref(&pushed.id));
    r.stop().await;
}

/// hgl-ai#1662 (BUILD-26): a seat resubmitting one build with fresh ids, and another seat
/// asking for the same, get one execution. Jobs claimed while it runs attach to it; one
/// claimed after it passed takes that pass. Every job gets its own receipt naming the
/// build that ran. Another head runs (the positive control).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identical_jobs_share_one_execution() {
    let Some(r) = Rig::start_with(Opts {
        dedupe: true,
        concurrency: Some(1),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let runs = r.root.join("runs");
    let go = r.root.join("go");
    let _go = GoOnDrop(go.clone());
    let recipe = format!(
        "repo = \"demo\"\n[[step]]\nname = \"check\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo $HGL_AI_BUILD_ID >> {runs} && while [ ! -e {go} ]; do sleep 0.1; done && test -f f.txt\"\n",
        runs = runs.display(),
        go = go.display(),
    );
    store::recipe_put(&r.bus, &recipe, None).await.unwrap();
    let executions = || {
        std::fs::read_to_string(&runs)
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect::<Vec<_>>()
    };
    // A lane admits once its configured tools are probed (their versions are identity).
    until("the lane's tools are probed", || async {
        r.lane.record().toolchains.contains_key("git")
    })
    .await;
    let head = &r.heads[1];
    let leader = r.job("20261211-100000-aaaaaa", head);
    r.send(&leader).await;
    until("the leader runs", || async { executions().len() == 1 }).await;
    // The same request again with fresh ids, from the same seat and another.
    let mut again = Vec::new();
    for (id, seat) in [
        ("20261211-100001-bbbbbb", "w1"),
        ("20261211-100002-cccccc", "w2"),
    ] {
        let mut j = r.job(id, head);
        j.requester = seat.into();
        r.send(&j).await;
        again.push(j);
    }
    for j in &again {
        until("the repeat attaches", || async {
            store::run_get(&r.bus, &j.id)
                .await
                .unwrap()
                .and_then(|s| s.reason)
                .is_some_and(|why| why == format!("attached to build {} on lab1", leader.id))
        })
        .await;
    }
    assert_eq!(r.lane.record().busy, 1, "subscribers take no slots");
    assert_eq!(r.lane.record().waiting, None);
    std::fs::write(&go, "").unwrap();
    assert_eq!(r.receipt(&leader.id).await.status, BuildStatus::Pass);
    for j in &again {
        let s = r.receipt(&j.id).await;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
        let reused = s.reused.expect("a repeat names the build that ran");
        assert_eq!(
            (reused.from.as_str(), reused.how),
            (leader.id.as_str(), hgl_ai_proto::build::ReuseKind::Attached)
        );
        assert_eq!(s.requester.as_deref(), Some(j.requester.as_str()));
    }
    // After the pass: answered at once, from the record.
    let late = r.job("20261211-100003-dddddd", head);
    r.send(&late).await;
    let s = r.receipt(&late.id).await;
    assert_eq!(
        s.reused.map(|u| (u.from, u.how)),
        Some((leader.id.clone(), hgl_ai_proto::build::ReuseKind::Pass))
    );
    assert_eq!(executions(), vec![leader.id.clone()]);
    // Another head is other work.
    let other = r.job("20261211-100004-eeeeee", &r.heads[0]);
    r.send(&other).await;
    assert_eq!(r.receipt(&other.id).await.status, BuildStatus::Pass);
    assert_eq!(executions(), vec![leader.id.clone(), other.id.clone()]);
    // Only builders write the records: they sit under the builder-only completion keys.
    let keys = r
        .bus
        .build_keys(hgl_ai_proto::build::ADMISSION_PREFIX)
        .await
        .unwrap();
    // One record per identity, and each leader's result under its own key.
    let records: Vec<_> = keys
        .iter()
        .filter(|k| k.matches('.').count() == 2)
        .collect();
    assert_eq!(records.len(), 2, "{keys:?}");
    for leader in [&leader.id, &other.id] {
        assert!(
            keys.iter().any(|k| k.ends_with(&format!(".{leader}"))),
            "{keys:?}"
        );
    }
    r.stop().await;
}

/// Finding 2: receipts go only to the build's own address and to a seat that may get them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reply_and_notify_must_be_receipt_seats() {
    let Some(r) = Rig::start().await else { return };
    let mut owner = r.job("20261127-110000-bbbbbb", &r.heads[0]);
    owner.reply_to = Seat::owner();
    r.send(&owner).await;
    let mut all = r.job("20261127-110000-cccccc", &r.heads[0]);
    all.reply_to = Seat::broadcast();
    r.send(&all).await;
    let mut to_builder = r.job("20261127-110000-dddddd", &r.heads[0]);
    to_builder.notify = Some(Seat::new("builder-lab2").unwrap());
    r.send(&to_builder).await;
    let ok = r.job("20261127-110000-eeeeee", &r.heads[0]);
    r.send(&ok).await;
    assert_eq!(r.receipt(&ok.id).await.status, BuildStatus::Pass);
    assert_eq!(r.last_seq("all").await, None, "no receipt broadcast");
    assert_eq!(r.last_seq("builder-lab2").await, None);
    for id in [&owner.id, &all.id, &to_builder.id] {
        assert!(
            store::run_get(&r.bus, id).await.unwrap().is_none(),
            "{id} was not run"
        );
    }
    r.stop().await;
}

/// Finding 8: a finished id answers only the request it was built for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_id_is_not_replayed_for_another_request() {
    let Some(r) = Rig::start().await else { return };
    let first = r.job("20261127-110000-ffffff", &r.heads[0]);
    r.send(&first).await;
    let s = r.receipt(&first.id).await;
    assert_eq!(s.head.as_deref(), Some(r.heads[0].as_str()));
    let seq = r.last_seq(&format!("r-{}", first.id)).await;
    // The same id for another head, a second later (a receipt then is a new note), with
    // a seat to notify: a replayed result would reach it.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let mut other = r.job(&first.id, &r.heads[1]);
    other.notify = Some(Seat::new("w5").unwrap());
    r.send(&other).await;
    let next = r.job("20261127-110000-abcdef", &r.heads[1]);
    r.send(&next).await;
    assert_eq!(r.receipt(&next.id).await.status, BuildStatus::Pass);
    assert_eq!(
        r.last_seq(&format!("r-{}", first.id)).await,
        seq,
        "no second receipt under the reused id"
    );
    assert_eq!(
        r.last_seq("w5").await,
        None,
        "no result for a request not built"
    );
    let kept = store::run_get(&r.bus, &first.id).await.unwrap().unwrap();
    assert_eq!(kept.head.as_deref(), Some(r.heads[0].as_str()));
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reply_and_notify_share_one_verdict_event() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    let mut job = r.job("20261127-110100-aaaaaa", &r.heads[0]);
    job.notify = Some(Seat::new("w5").unwrap());
    let pause = r
        .bus
        .pause_write_fixture(&job.notify.as_ref().unwrap().subject(), 0);
    r.send(&job).await;
    assert_eq!(r.receipt(&job.id).await.status, BuildStatus::Pass);
    pause.wait().await;
    assert_eq!(store::trim(&r.bus, 0).await.unwrap(), 1);
    service::prune_logs(&r.lane.logs, 0);
    let dir = r.lane.logs.join(&job.id);
    assert!(
        dir.join(store::SUMMARY_FILE).is_file(),
        "notify still pending"
    );
    pause.wait().await;
    r.halt().await;
    assert!(r.last_seq("w5").await.is_some());
    assert_eq!(r.inbox_counts().await.0, 0);
    service::prune_logs(&r.lane.logs, 0);
    assert!(!dir.exists(), "published results can be pruned");
    let events = r
        .bus
        .history(
            hgl_ai_proto::STREAM_EVENTS,
            &hgl_ai_proto::EventKind::Verdict.subject(),
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap();
    assert_eq!(events.len(), 1, "reply_to and notify share one event");
    let event: hgl_ai_proto::Event = serde_json::from_slice(&events[0].payload).unwrap();
    assert_eq!(event.pr, None);
    assert_eq!(event.progress.as_deref(), Some(job.id.as_str()));
    assert!(!event.id.contains("w5") && !event.id.contains("r-"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancellation_follows_a_racing_claim_and_survives_progress_before_subscription() {
    use hgl_ai_build::exec::Cancel;
    let Some(r) = Rig::start().await else { return };
    let job = r.job("20261213-080003-aaaaaa", &r.heads[1]);
    let mut run = hgl_ai_build::request::queued(&job, &r.lane.record());
    store::run_put(&r.bus, &run).await.unwrap();
    let pause = r
        .bus
        .pause_write_fixture(&hgl_ai_proto::build::run_key(&job.id), 0);
    let claim = async {
        pause.wait().await;
        run.status = BuildStatus::Running;
        store::run_put(&r.bus, &run).await.unwrap();
        pause.wait().await;
    };
    let (request, ()) = tokio::join!(
        store::cancel(&r.bus, &job.id, Some("cancelled by w1"), |_| true),
        claim
    );
    assert!(store::cancelling(&request.unwrap()));
    assert!(!store::run_put_claimed(&r.bus, &run, &job, 1).await.unwrap());
    let stop = Cancel::default();
    let wake = Arc::new(tokio::sync::Notify::new());
    let signal = wake.clone();
    let _hook = stop.hook(move || signal.notify_one());
    let (renew, _early) = tokio::sync::mpsc::channel(1);
    let ((), requested) = store::cancellable(&r.bus, &job.id, &stop, &renew, wake.notified()).await;
    assert_eq!(requested.as_deref(), Some("cancelled by w1"));
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_while_down_survives_restart_and_a_committed_result_refuses_a_late_stop() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    let stopped = r.job("20261213-080004-aaaaaa", &r.heads[1]);
    let ended = r.job("20261213-080005-aaaaaa", &r.heads[1]);
    let mut deliveries = Vec::new();
    for job in [&stopped, &ended] {
        let mut run = hgl_ai_build::request::queued(job, &r.lane.record());
        run.status = BuildStatus::Running;
        store::run_put(&r.bus, &run).await.unwrap();
        r.send(job).await;
        deliveries.push(take_as_former(&r, &job.id).await);
        let dir = r.lane.logs.join(&job.id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("request.json"), serde_json::to_vec(job).unwrap()).unwrap();
        if job == &ended {
            run.status = BuildStatus::Pass;
            run.ended_at = Some("20261213T080006Z".into());
            store::write_final(&dir, &run).unwrap();
        }
    }
    for delivery in deliveries {
        delivery.nak(Duration::ZERO).await.unwrap();
    }
    let cancel = |id| store::cancel(&r.bus, id, Some("cancelled by w1"), |_| true);
    assert!(store::cancelling(&cancel(&stopped.id).await.unwrap()));
    // The saved result seals the run, then writes its completion and final run.
    let pause = r
        .bus
        .pause_write_fixture(&hgl_ai_proto::build::run_key(&ended.id), 1);
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    pause.wait().await;
    let late = cancel(&ended.id).await.unwrap_err();
    pause.wait().await;
    assert!(late.to_string().contains("already ended"), "{late}");
    assert_eq!(r.receipt(&ended.id).await.status, BuildStatus::Pass);
    let result = r.receipt(&stopped.id).await;
    assert_eq!(result.status, BuildStatus::Stopped);
    assert_eq!(result.reason.as_deref(), Some("cancelled by w1"));
    assert!(result.steps.is_empty());
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_a_live_gate_reaps_the_step_and_releases_the_only_slot() {
    use hgl_ai_proto::build::{StepStatus, VerdictValue, VerdictWord};
    let Some(r) = Rig::start_with(Opts {
        concurrency: Some(1),
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let recipe = r#"repo = "demo"
[[step]]
name = "block"
run = "mkfifo wait && cat wait | cat"
memcap_gb = 1
time = "2m"
[[step]]
name = "quick"
run = "true"
memcap_gb = 1
time = "2m"
"#;
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let job = gate_job(&r, "20261213-080001-aaaaaa", &r.heads[1], mine());
    let next = step_job(&r, "20261213-080002-aaaaaa", "quick");
    let mut run = r.watch_run(&job.id).await;
    send_pr(&r, &job).await;
    run.step_running().await;
    r.send(&next).await;
    assert!(
        store::cancel(&r.bus, &job.id, Some("cancelled by w1"), |_| false)
            .await
            .is_err()
    );
    assert!(store::cancel_queued(&r.bus, &job.id).await.is_err());
    let pending = store::cancel(&r.bus, &job.id, Some("cancelled by w1"), |s| {
        s.requester.as_deref() == Some("w1")
    })
    .await
    .unwrap();
    assert!(store::cancelling(&pending));
    let done = r.receipt(&job.id).await;
    assert_eq!(done.status, BuildStatus::Stopped, "{done:?}");
    assert_eq!(done.reason.as_deref(), Some("cancelled by w1"));
    assert_eq!(done.steps[0].status, StepStatus::Stopped);
    assert_eq!(done.steps[1].status, StepStatus::Stopped);
    assert_eq!(
        store::run_get(&r.bus, &job.id).await.unwrap().unwrap(),
        done
    );
    let (_, raw) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    let verdict = VerdictValue::parse(&raw.unwrap()).unwrap();
    assert_eq!(verdict.word, VerdictWord::NotRun);
    assert_eq!(verdict.reason, done.reason);
    assert_eq!(r.receipt(&next.id).await.status, BuildStatus::Pass);
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_ahead_build_stops_its_running_step_and_publishes_the_result() {
    let Some(r) = Rig::start().await else { return };
    let recipe = r#"repo = "demo"
[[step]]
name = "check"
run = "mkfifo wait && cat wait"
memcap_gb = 1
time = "2m"
"#;
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let mut job = gate_job(&r, "20261213-080000-aaaaaa", &r.heads[1], mine());
    job.at_ready = true;
    let mut run = r.watch_run(&job.id).await;
    send_pr(&r, &job).await;
    run.step_running().await;
    let queue = serde_json::json!({"stopping": [job.id]});
    r.bus
        .state_put("coord.ahead.demo", &queue.to_string())
        .await
        .unwrap();
    let stopped = r.receipt(&job.id).await;
    assert_eq!(stopped.status, BuildStatus::Stopped, "{stopped:?}");
    assert_eq!(
        stopped.reason.as_deref(),
        Some("ahead pull request landed or closed")
    );
    assert_eq!(
        store::run_get(&r.bus, &job.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        BuildStatus::Stopped
    );
    r.stop().await;
}

/// Finding 5: a second builder for the same label (a second `builder run`) refuses to
/// start, and its startup cleanup never touches the running build's checkout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_builder_per_label() {
    let Some(r) = Rig::start().await else { return };
    let slow = "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"sleep 3 && test -f f.txt\"\nmemcap_gb = 1\ntime = \"2m\"\n";
    store::recipe_put(&r.bus, slow, None).await.unwrap();
    let job = r.job("20261127-130000-aaaaaa", &r.heads[0]);
    let mut run = r.watch_run(&job.id).await;
    r.send(&job).await;
    run.step_running().await;
    let (tx, second) = r.second();
    let ended = tokio::time::timeout(Duration::from_secs(15), second).await;
    let _ = tx.send(true);
    let err = match ended {
        Ok(Ok(Err(e))) => e.to_string(),
        other => panic!("the second builder did not refuse: {other:?}"),
    };
    assert!(err.contains("lab1"), "{err}");
    assert_eq!(r.receipt(&job.id).await.status, BuildStatus::Pass);
    r.stop().await;
}

/// hgl-ai#1136, the jobs abandoned on hgl-ai#810 (2026-12-03): a builder whose binary is
/// replaced mid-job finishes and publishes that job, takes no new one, then stops on its
/// own; the next builder (the new binary) takes the job that waited.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_binary_restarts_the_builder_between_jobs() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    let recipe = r#"repo = "demo"
[[step]]
name = "check"
run = 'echo started >> "$HGL_AI_BUILD_DIR/trace"; while [ ! -e "$HGL_AI_BUILD_DIR/release" ]; do sleep 0.05; done; test -f f.txt'
memcap_gb = 1
time = "2m"
"#;
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let running = r.job("20261205-160000-aaaaaa", &r.heads[0]);
    let waiting = r.job("20261205-160001-bbbbbb", &r.heads[1]);
    let mut run = r.watch_run(&running.id).await;
    r.send(&running).await;
    // The job checks out in its build slot, the lane's only one so far: the step runs
    // once the checkout is done (hgl-ai#1939).
    run.step_running().await;
    let slots = r.root.join("work/builder/cargo-cache").join(mine());
    let build = || {
        std::fs::read_dir(&slots)
            .ok()?
            .flatten()
            .next()
            .map(|e| e.path().join("build"))
    };
    // One slot: the second job waits in the inbox while the first runs.
    r.send(&waiting).await;
    r.drain.send(true).unwrap();
    let svc = r.svc.take().unwrap();
    assert!(!svc.is_finished(), "the builder stopped mid-job");
    std::fs::write(build().unwrap().join("release"), "").unwrap();
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .expect("the drained builder did not stop")
        .unwrap()
        .unwrap();
    let receipt = r.receipt(&running.id).await;
    assert_eq!(receipt.status, BuildStatus::Pass, "{receipt:?}");
    // With its slot busy the lane may already hold the job, shown queued, when it sees
    // the drain; it hands it back unstarted (hgl-ai#1939).
    let left = store::run_get(&r.bus, &waiting.id).await.unwrap();
    assert!(
        left.as_ref()
            .is_none_or(|s| s.status == BuildStatus::Queued),
        "the draining builder took a new job: {left:?}"
    );
    // The waiting job needs no release.
    let plain = "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"test -f f.txt\"\nmemcap_gb = 1\ntime = \"2m\"\n";
    store::recipe_put(&r.bus, plain, None).await.unwrap();
    let (tx, next) = r.second();
    assert_eq!(r.receipt(&waiting.id).await.status, BuildStatus::Pass);
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(60), next)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    // The first job ran once, under the first builder.
    let summary = store::run_get(&r.bus, &running.id).await.unwrap().unwrap();
    assert_eq!(summary.status, BuildStatus::Pass);
}

/// Finding 5 across hosts: a lease another host holds keeps this one out; one a gone
/// builder of this host left is taken over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hub_lease_names_the_builder() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    assert!(
        r.bus.lock_get("builder.lab1").await.unwrap().is_none(),
        "released at the end"
    );
    let other = r
        .bus
        .lock_acquire(
            "builder.lab1",
            "lab9 pid 4242 (builder) id 0011223344556677",
        )
        .await
        .unwrap();
    let (tx, svc) = r.second();
    let err = match tokio::time::timeout(Duration::from_secs(15), svc).await {
        Ok(Ok(Err(e))) => e.to_string(),
        other => panic!("served beside another host's builder: {other:?}"),
    };
    let _ = tx.send(true);
    assert!(err.contains("served by lab9 pid 4242 (builder)"), "{err}");
    assert!(other.release().await.unwrap());
    // A builder of this host that died left its lease: taken over.
    let id = hgl_ai_bridge::holder::host_id(&r.cfg.data_dir().unwrap());
    let _gone = r
        .bus
        .lock_acquire(
            "builder.lab1",
            &format!("lab1 pid 999999 (builder) id {id}"),
        )
        .await
        .unwrap();
    let (tx, svc) = r.second();
    let ok = r.job("20261127-130000-bbbbbb", &r.heads[0]);
    r.send(&ok).await;
    assert_eq!(r.receipt(&ok.id).await.status, BuildStatus::Pass);
    let held = r.bus.lock_get("builder.lab1").await.unwrap().unwrap();
    assert!(
        held.holder.starts_with(&format!(
            "lab1 pid {} (builder) id {id}",
            std::process::id()
        )),
        "{held:?}"
    );
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    r.stop().await;
}

/// Carbon's second review, finding 2: a lane that loses its lease takes the process down
/// with an error, so the service manager restarts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_lease_ends_the_service_with_an_error() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    // A watchdog: a macOS session lane provisions its rustup home before its first record
    // (BUILD-19).
    let deadline = Instant::now() + Duration::from_secs(120);
    let held = loop {
        if let Some(h) = r.bus.lock_get("builder.lab1").await.unwrap()
            && r.bus
                .builders()
                .await
                .unwrap()
                .iter()
                .any(|b| b.label == "lab1")
        {
            break h.holder;
        }
        assert!(Instant::now() < deadline, "no lease and builder record");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let thief = "lab9 pid 1 (builder) id 00000000";
    let _thief = loop {
        match r.bus.lock_take_over("builder.lab1", thief, &held).await {
            Ok(lease) => break lease,
            Err(hgl_ai_bus::BusError::Held { holder, .. }) if holder == held => {
                assert!(Instant::now() < deadline, "lease renewal kept winning");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("taking over the lease: {e}"),
        }
    };
    assert_eq!(
        r.bus
            .lock_get("builder.lab1")
            .await
            .unwrap()
            .unwrap()
            .holder,
        thief
    );
    let svc = r.svc.take().unwrap();
    match tokio::time::timeout(Duration::from_secs(15), svc).await {
        Ok(Ok(Err(e))) => assert!(e.to_string().contains("lease"), "{e}"),
        other => panic!("the service went on, or ended clean: {other:?}"),
    }
    // The builder record is the new holder's to keep: the lane that lost the lease does
    // not delete it on its way out (Carbon's check of #12's round-two fixes, note 3).
    assert!(
        r.bus
            .builders()
            .await
            .unwrap()
            .iter()
            .any(|b| b.label == "lab1"),
        "the record was deleted by a lane no longer holding the lease"
    );
}

/// Note 3: a lane that fails to open its inbox gives its lease and tasks back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lane_that_cannot_open_its_inbox_leaves_nothing_behind() {
    let before: Before = Box::new(|_: &Arc<Bus>, url: &str, token: &str| {
        let (url, token) = (url.to_string(), token.to_string());
        Box::pin(async move {
            // No notes stream: the inbox cannot be opened.
            let c = async_nats::ConnectOptions::with_token(token)
                .connect(url.as_str())
                .await
                .unwrap();
            async_nats::jetstream::new(c)
                .delete_stream(hgl_ai_proto::STREAM_NOTES)
                .await
                .unwrap();
        })
    });
    let Some(mut r) = Rig::start_with(Opts {
        before: Some(before),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let svc = r.svc.take().unwrap();
    match tokio::time::timeout(Duration::from_secs(15), svc).await {
        Ok(Ok(Err(_))) => {}
        other => panic!("expected the lane to fail: {other:?}"),
    }
    // Two refresh periods later: no lease kept alive, no record rewritten.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(
        r.bus.lock_get("builder.lab1").await.unwrap().is_none(),
        "the lease was kept"
    );
    r.bus.builder_del("lab1").await.unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(
        r.bus.builders().await.unwrap().is_empty(),
        "a heartbeat still writes the record"
    );
}

/// Finding 2: one lane that cannot serve (its lease held elsewhere) ends the whole
/// service, the other lane with it, instead of leaving it dead beside a running one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lane_that_cannot_serve_ends_the_service() {
    let before: Before = Box::new(|bus: &Arc<Bus>, _: &str, _: &str| {
        let bus = bus.clone();
        Box::pin(async move {
            let l = bus
                .lock_acquire("builder.win1", "lab9 pid 1 (builder) id 00000000")
                .await
                .unwrap();
            std::mem::forget(l);
        })
    });
    let Some(mut r) = Rig::start_with(Opts {
        remote: true,
        before: Some(before),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let svc = r.svc.take().unwrap();
    match tokio::time::timeout(Duration::from_secs(15), svc).await {
        Ok(Ok(Err(e))) => assert!(e.to_string().contains("win1"), "{e}"),
        other => panic!("the service went on with a dead lane: {other:?}"),
    }
}

/// Carbon's second review, finding 3: two hosts that share a label by mistake have
/// different host ids; neither takes the other's lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_label_on_another_host_is_not_taken_over() {
    let Some(r) = Rig::start().await else { return };
    let deadline = Instant::now() + Duration::from_secs(10);
    while r.bus.lock_get("builder.lab1").await.unwrap().is_none() {
        assert!(Instant::now() < deadline, "no lease");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Another machine: its own work root and data directory (so its own host id).
    let mut cfg = r.cfg.clone();
    cfg.paths.work_root = r.root.join("other-work").display().to_string();
    cfg.paths.data_dir = r.root.join("other-data").display().to_string();
    let lanes = service::lanes(&cfg, fake_ssh()).unwrap();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let svc = tokio::spawn(service::serve(r.bus.clone(), lanes, r.settings.clone(), rx));
    let ended = tokio::time::timeout(Duration::from_secs(15), svc).await;
    let _ = tx.send(true);
    match ended {
        Ok(Ok(Err(e))) => assert!(e.to_string().contains("served by"), "{e}"),
        other => panic!("took the other host's lease: {other:?}"),
    }
    let ok = r.job("20261127-140000-aaaaaa", &r.heads[0]);
    r.send(&ok).await;
    assert_eq!(
        r.receipt(&ok.id).await.status,
        BuildStatus::Pass,
        "the first serves on"
    );
    r.stop().await;
}

/// The interval the service reports its lease went unconfirmed, from the error a
/// partitioned builder stops with (`... was not refreshed for 2.414123056s (no answer)`).
fn unconfirmed(e: &str) -> Duration {
    let text = e
        .split("was not refreshed for ")
        .nth(1)
        .unwrap_or_else(|| panic!("no unconfirmed interval in {e:?}"));
    let secs = text
        .split(' ')
        .next()
        .and_then(|t| t.strip_suffix('s'))
        .unwrap_or_else(|| panic!("no seconds in {text:?}"));
    Duration::from_secs_f64(
        secs.parse()
            .unwrap_or_else(|_| panic!("bad seconds in {text:?}")),
    )
}

/// Controlled clock for `a_partitioned_builder_stops_before_its_lease_expires` so
/// real checkout and process startup never race a short wall-clock lease deadline.
struct ControlledLeaseClock {
    now: tokio::sync::watch::Sender<Duration>,
    sleeps: tokio::sync::watch::Sender<u64>,
    timeouts: tokio::sync::watch::Sender<u64>,
}

impl ControlledLeaseClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: tokio::sync::watch::channel(Duration::ZERO).0,
            sleeps: tokio::sync::watch::channel(0).0,
            timeouts: tokio::sync::watch::channel(0).0,
        })
    }

    fn advance(&self, d: Duration) {
        self.now.send_modify(|t| *t += d);
    }

    async fn wait_sleep(&self, count: u64) {
        let mut rx = self.sleeps.subscribe();
        rx.wait_for(|&n| n >= count).await.unwrap();
    }

    async fn wait_confirm(&self, count: u64) {
        let mut rx = self.timeouts.subscribe();
        rx.wait_for(|&n| n >= count).await.unwrap();
    }
}

impl service::LeaseClock for ControlledLeaseClock {
    fn now(&self) -> Duration {
        *self.now.borrow()
    }

    fn sleep_for(
        &self,
        d: Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let mut rx = self.now.subscribe();
        let target = *rx.borrow_and_update() + d;
        self.sleeps.send_modify(|n| *n += 1);
        Box::pin(async move {
            let _ = rx.wait_for(|t| *t >= target).await;
        })
    }

    fn timeout_refresh<'a>(
        &'a self,
        d: Duration,
        fut: std::pin::Pin<
            Box<dyn std::future::Future<Output = hgl_ai_bus::Result<()>> + Send + 'a>,
        >,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<hgl_ai_bus::Result<()>>> + Send + 'a>,
    > {
        let mut rx = self.now.subscribe();
        let target = *rx.borrow_and_update() + d;
        self.timeouts.send_modify(|n| *n += 1);
        Box::pin(async move {
            tokio::select! {
                res = fut => Some(res),
                _ = rx.wait_for(|t| *t >= target) => None,
            }
        })
    }
}

/// Finding 3: cut off from the hub, a builder stops before its lease can expire and
/// another take it: no refresh confirmed for half the bucket's `max_age` ends it.
///
/// hgl-ai#1582, hgl-ai#1969: real git checkout and step startup run before the controlled
/// lease clock advances; after the step starts, a real refresh succeeds, then the proxy
/// cut drives missed refreshes across half-`max_age` (`< max_age`), ending the lane and
/// marking the build requeued.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partitioned_builder_stops_before_its_lease_expires() {
    let clock = ControlledLeaseClock::new();
    let Some(mut r) = Rig::start_with(Opts {
        proxy: true,
        lease_clock: Some(clock.clone()),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let slow = "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"echo started; sleep 30\"\nmemcap_gb = 1\ntime = \"2m\"\n";
    store::recipe_put(&r.bus, slow, None).await.unwrap();
    let job = r.job("20261127-140000-bbbbbb", &r.heads[0]);
    let step_log = r
        .root
        .join("work/builder/logs/lab1")
        .join(&job.id)
        .join("check.log");
    let mut run = r.watch_run(&job.id).await;
    r.send(&job).await;
    run.step_running().await;
    until("the step did not start", || async {
        std::fs::read_to_string(&step_log).is_ok_and(|text| text.contains("started"))
    })
    .await;

    // A real refresh succeeds before the partition and resets `ok_at`.
    clock.wait_sleep(1).await;
    clock.advance(Duration::from_millis(300));
    clock.wait_sleep(2).await;

    r.cut
        .as_ref()
        .unwrap()
        .store(true, std::sync::atomic::Ordering::SeqCst);

    // One unconfirmed refresh before `max_age / 2` warns without stopping the builder.
    clock.advance(Duration::from_millis(300));
    clock.wait_confirm(2).await;
    clock.advance(Duration::from_millis(300));
    clock.wait_sleep(3).await;

    // Reaching half-`max_age` (60 s < 120 s `LOCKS_MAX_AGE`) stops the lane.
    clock.advance(hgl_ai_bus::LOCKS_MAX_AGE / 2);
    clock.wait_confirm(3).await;
    clock.advance(Duration::from_millis(300));

    let svc = r.svc.take().unwrap();
    match tokio::time::timeout(Duration::from_secs(60), svc).await {
        Ok(Ok(Err(e))) => {
            let e = e.to_string();
            assert!(e.contains("not refreshed"), "{e}");
            let gap = unconfirmed(&e);
            assert!(
                gap >= hgl_ai_bus::LOCKS_MAX_AGE / 2 && gap < hgl_ai_bus::LOCKS_MAX_AGE,
                "{e}"
            );
        }
        other => panic!("a partitioned builder went on: {other:?}"),
    }
    // The queued write could not land: the build is marked to run again after a restart.
    assert!(
        r.root
            .join("work/builder/logs/lab1")
            .join(&job.id)
            .join("requeued")
            .is_file(),
        "no requeue marker"
    );
}

async fn log_fixture() -> Option<(Rig, hgl_ai_proto::build::Summary)> {
    let r = Rig::start().await?;
    let recipe = "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"printf abcdef; printf report > report.xml\"\nartifacts = [\"report.xml\"]\nmemcap_gb = 1\ntime = \"2m\"\n";
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let job = r.job("20261127-110000-bababa", &r.heads[0]);
    r.send(&job).await;
    let summary = r.receipt(&job.id).await;
    assert_eq!(summary.status, BuildStatus::Pass);
    Some((r, summary))
}

async fn log_read(
    r: &Rig,
    summary: &hgl_ai_proto::build::Summary,
    step: &str,
    bytes: Option<&str>,
) -> Result<Vec<u8>, String> {
    hgl_ai_build::log::request(
        &r.bus,
        Seat::new("w1").unwrap(),
        "lab1",
        &summary.id,
        Some(step.into()),
        bytes.map(str::to_string),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn log_ranges_are_bounded() {
    let Some((r, summary)) = log_fixture().await else {
        return;
    };
    let log_path = r
        .root
        .join("work/builder/logs/lab1")
        .join(&summary.id)
        .join("check.log");
    std::fs::write(&log_path, vec![b'x'; 100_000]).unwrap();
    assert_eq!(
        log_read(&r, &summary, "check", Some("0-999999"))
            .await
            .unwrap()
            .len(),
        64 << 10
    );
    assert_eq!(
        log_read(&r, &summary, "check", None).await.unwrap().len(),
        64 << 10
    );
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn log_access_is_limited_to_summary_steps_and_artifacts() {
    let Some((r, summary)) = log_fixture().await else {
        return;
    };
    assert_eq!(
        log_read(&r, &summary, "check", Some("1-4")).await.unwrap(),
        b"bcd"
    );
    assert_eq!(
        log_read(&r, &summary, &summary.steps[0].artifacts[0], None)
            .await
            .unwrap(),
        b"report"
    );
    assert!(log_read(&r, &summary, "status.json", None).await.is_err());
    assert!(
        log_read(&r, &summary, "../status.json", None)
            .await
            .is_err()
    );
    let log_path = r
        .root
        .join("work/builder/logs/lab1")
        .join(&summary.id)
        .join("check.log");
    let artifact_path = log_path
        .parent()
        .unwrap()
        .join(&summary.steps[0].artifacts[0]);
    std::fs::remove_file(&artifact_path).unwrap();
    std::os::unix::fs::symlink(
        log_path.parent().unwrap().join("status.json"),
        &artifact_path,
    )
    .unwrap();
    assert!(
        log_read(&r, &summary, &summary.steps[0].artifacts[0], None)
            .await
            .is_err()
    );
    r.stop().await;
}

#[tokio::test]
async fn restart_abandons_owned_runs_and_skips_cancelled_deliveries() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    let builder = service::lanes(&r.cfg, PathBuf::from("ssh")).unwrap()[0].record();
    r.halt().await;
    let job = r.job("20261127-150000-ababab", &r.heads[0]);
    let mut running = hgl_ai_build::request::queued(&job, &builder);
    running.status = BuildStatus::Running;
    store::run_put(&r.bus, &running).await.unwrap();
    assert!(store::cancel_queued(&r.bus, &job.id).await.is_err());
    r.send(&job).await;
    let mut foreground = running.clone();
    foreground.id = "20261127-150000-cacaca".into();
    foreground.builder_job = false;
    store::run_put(&r.bus, &foreground).await.unwrap();
    let mut stopped_foreground = foreground.clone();
    stopped_foreground.id = "20261127-150000-eeeeee".into();
    stopped_foreground.status = BuildStatus::Paused;
    let owner =
        hgl_ai_build::orphan::ForegroundRun::register(&r.cfg, &stopped_foreground.id).unwrap();
    owner.record_start(&stopped_foreground).unwrap();
    store::run_put(&r.bus, &stopped_foreground).await.unwrap();
    drop(owner);
    let mut foreign = running.clone();
    foreign.id = "20261127-150000-dadada".into();
    foreign.host = "other".into();
    store::run_put(&r.bus, &foreign).await.unwrap();
    let cancelled = r.job("20261127-150000-bcbcbc", &r.heads[0]);
    store::run_put(&r.bus, &hgl_ai_build::request::queued(&cancelled, &builder))
        .await
        .unwrap();
    store::cancel_queued(&r.bus, &cancelled.id).await.unwrap();
    r.send(&cancelled).await;
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    for (id, reason) in [
        (&job.id, "owner restarted"),
        (&cancelled.id, store::CANCELLED),
    ] {
        let refusal = r.receipt(id).await;
        assert_eq!(refusal.status, BuildStatus::NotRun);
        assert_eq!(refusal.reason.as_deref(), Some(reason));
        assert!(refusal.steps.is_empty());
    }
    for id in [&job.id, &stopped_foreground.id] {
        let stopped = store::run_get(&r.bus, id).await.unwrap().unwrap();
        assert_eq!(stopped.status, BuildStatus::Stopped);
        assert_eq!(stopped.reason.as_deref(), Some("owner restarted"));
        assert!(stopped.ended_at.is_some());
    }
    for expected in [foreground, foreign] {
        assert_eq!(
            store::run_get(&r.bus, &expected.id).await.unwrap(),
            Some(expected)
        );
    }
    r.stop().await;
}

/// hgl-ai#1699: a build the builder stopped to run again, whose queued write did not land
/// (the hub still shows it running), is not stopped as `owner restarted` at the next start:
/// its redelivery claims and runs it.
#[tokio::test]
async fn a_requeued_build_is_run_again_after_a_restart() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    let builder = service::lanes(&r.cfg, PathBuf::from("ssh")).unwrap()[0].record();
    r.halt().await;
    let job = r.job("20261127-150000-acacac", &r.heads[0]);
    let mut running = hgl_ai_build::request::queued(&job, &builder);
    running.status = BuildStatus::Running;
    store::run_put(&r.bus, &running).await.unwrap();
    let dir = r.root.join("work/builder/logs/lab1").join(&job.id);
    // What the first run left: the request it was claimed for, and the marker.
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("request.json"), serde_json::to_vec(&job).unwrap()).unwrap();
    std::fs::write(dir.join("requeued"), b"").unwrap();
    r.send(&job).await;
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    let done = r.receipt(&job.id).await;
    assert_eq!(done.status, BuildStatus::Pass, "{:?}", done.reason);
    assert!(
        !dir.join("requeued").exists(),
        "the marker outlived the claim"
    );
    r.stop().await;
}

/// Set the age of `path`'s modification time.
fn age_file(path: &Path, age: Duration) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - age)
        .unwrap();
}

/// hgl-ai#1699: a build claimed (the hub shows it running) and handed back while it waits
/// for its remote, by a shutdown, is not stopped as `owner restarted` when the builder
/// starts again: its redelivery runs it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_handed_back_in_the_remote_wait_runs_after_a_restart() {
    let Some(mut r) = Rig::start_with(Opts {
        remote: true,
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let (go, marks) = (r.root.join("go"), r.root.join("marks"));
    let _release = GoOnDrop(go.clone());
    let recipe = format!(
        "repo = \"demo\"\n[[step]]\nname = \"long\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"long $HGL_AI_BUILD_ID\\\" >> {m} && while [ ! -e {g} ]; do sleep 0.1; done\"\n",
        m = marks.display(),
        g = go.display(),
    );
    store::recipe_put(&r.bus, &recipe, None).await.unwrap();
    let job = r.job("20261211-120000-0a0a0a", &r.heads[0]);
    r.send_to(&job, "builder-win1").await;
    until("the remote build did not start", || async {
        std::fs::read_to_string(&marks).is_ok_and(|m| m.contains("long "))
    })
    .await;
    // The remote goes away mid-step: the build waits for it to come back.
    std::fs::write(r.root.join("winbox/down"), "").unwrap();
    until("the build did not lose its remote", || async {
        r.bus
            .builders()
            .await
            .unwrap()
            .iter()
            .any(|b| b.label == "win1" && !b.reachable)
    })
    .await;
    // The shutdown ends the wait; the job goes back to the inbox.
    r.halt().await;
    assert_eq!(
        store::run_get(&r.bus, &job.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        BuildStatus::Running,
        "the hub shows it running"
    );
    // The remote is back, the step ends, and the builder starts again.
    std::fs::remove_file(r.root.join("winbox/down")).unwrap();
    std::fs::write(&go, "").unwrap();
    let cfg = r.cfg.clone();
    let (stop, hup, svc) = r.incoming(&cfg, None);
    r.stop = stop;
    r.hup = hup;
    r.svc = Some(svc);
    let done = r.receipt(&job.id).await;
    assert_eq!(done.status, BuildStatus::Pass, "{:?}", done.reason);
    r.stop().await;
}

async fn trigger_builder_sweep(r: &Rig, now: i64) {
    use hgl_ai_proto::timer::{PendingTick, SCHEDULE_BUILDER_SWEEP, TimerName, tick_event_id};
    let schedule = TimerName::new(SCHEDULE_BUILDER_SWEEP).unwrap();
    let tick = PendingTick {
        id: tick_event_id(&schedule, i128::from(now), 1, 1),
        seq: 1,
        due: now,
        fired_at: now,
        not_after: now + 120,
        manual: true,
    };
    r.bus
        .publish_hub_event(&tick.to_event(&schedule, "scheduler"))
        .await
        .unwrap();
}

/// hgl-ai#1699: a sweep that comes before the delayed redelivery leaves an overdue
/// requeued build alone, however long the delivery waits (a lost NAK, a busy slot: here
/// an hour past the marker), unlike an overdue run with no marker; the redelivery then
/// claims and runs it. Once the stream has dropped the job's note (14 days) its marker
/// no longer holds the sweep off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sweep_before_the_redelivery_leaves_a_requeued_build() {
    let Some(r) = Rig::start().await else {
        return;
    };
    until("builder startup", || async {
        r.bus
            .builders()
            .await
            .unwrap()
            .iter()
            .any(|b| b.label == r.lane.label)
    })
    .await;
    let now = chrono::Utc::now().timestamp();
    let old = hgl_ai_proto::timer::secs_to_stamp(now - r.cfg.turn_timeout().as_secs() as i64 - 600);
    let builder = r.lane.record();
    let job = r.job("20261127-150000-000000", &r.heads[0]);
    // Ids sort by key: the unmarked run, stopped by the same sweep, comes after.
    let unmarked = r.job("20261127-150000-000001", &r.heads[0]);
    let mut marked_run = hgl_ai_build::request::queued(&job, &builder);
    marked_run.status = BuildStatus::Running;
    marked_run.started_at = old.clone();
    let mut unmarked_run = hgl_ai_build::request::queued(&unmarked, &builder);
    unmarked_run.status = BuildStatus::Running;
    unmarked_run.started_at = old.clone();
    let gone = r.job("20261127-150000-000002", &r.heads[0]);
    let mut gone_run = hgl_ai_build::request::queued(&gone, &builder);
    gone_run.status = BuildStatus::Running;
    gone_run.started_at = old;
    for run in [&marked_run, &unmarked_run, &gone_run] {
        store::run_put(&r.bus, run).await.unwrap();
    }
    let logs = r.root.join("work/builder/logs/lab1");
    let dir = logs.join(&job.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("request.json"), serde_json::to_vec(&job).unwrap()).unwrap();
    std::fs::write(dir.join("requeued"), b"").unwrap();
    age_file(&dir.join("requeued"), Duration::from_secs(3600));
    // Its note is older than the stream keeps: no delivery can come.
    let gone_dir = logs.join(&gone.id);
    std::fs::create_dir_all(&gone_dir).unwrap();
    std::fs::write(gone_dir.join("requeued"), b"").unwrap();
    age_file(&gone_dir.join("requeued"), Duration::from_secs(15 * 86_400));
    trigger_builder_sweep(&r, now).await;
    // Both stopped, and the marked one is read before either: ids sort by key.
    for id in [&unmarked.id, &gone.id] {
        until("orphan sweep", || async {
            store::run_get(&r.bus, id)
                .await
                .unwrap()
                .is_some_and(|s| s.status == BuildStatus::Stopped)
        })
        .await;
    }
    let kept = store::run_get(&r.bus, &job.id).await.unwrap().unwrap();
    assert_eq!(kept.status, BuildStatus::Running, "{:?}", kept.reason);
    r.send(&job).await;
    let done = r.receipt(&job.id).await;
    assert_eq!(done.status, BuildStatus::Pass, "{:?}", done.reason);
    r.stop().await;
}

#[tokio::test]
async fn a_sweep_stops_old_unheld_runs_and_preserves_recent_and_live_runs() {
    use hgl_ai_proto::timer::{PendingTick, SCHEDULE_BUILDER_SWEEP, TimerName, tick_event_id};

    let Some(r) = Rig::start().await else {
        return;
    };
    until("builder startup", || async {
        r.bus
            .builders()
            .await
            .unwrap()
            .iter()
            .any(|b| b.label == r.lane.label)
    })
    .await;
    let now = chrono::Utc::now().timestamp();
    let builder = r.lane.record();
    let build = |id, started| {
        let mut run = hgl_ai_build::request::queued(&r.job(id, &r.heads[0]), &builder);
        run.started_at = hgl_ai_proto::timer::secs_to_stamp(started);
        run.status = BuildStatus::Paused;
        run
    };
    let old = now - r.cfg.turn_timeout().as_secs() as i64 - 600;
    let gone = build("20261127-150000-000001", old);
    let live = build("20261127-150000-000002", old);
    let recent = build("20261127-150000-000003", now);
    // This also represents an outgoing process whose jobs outlive the new lane's lease.
    let path = r.lane.logs.with_extension("live").join(&live.id);
    let _held = hgl_ai_build::lock::FileLock::try_lock(&path)
        .unwrap()
        .unwrap();
    for run in [&gone, &live, &recent] {
        store::run_put(&r.bus, run).await.unwrap();
    }
    let schedule = TimerName::new(SCHEDULE_BUILDER_SWEEP).unwrap();
    let tick = PendingTick {
        id: tick_event_id(&schedule, i128::from(now), 1, 1),
        seq: 1,
        due: now,
        fired_at: now,
        not_after: now + 120,
        manual: true,
    };
    r.bus
        .publish_hub_event(&tick.to_event(&schedule, "scheduler"))
        .await
        .unwrap();
    until("orphan sweep", || async {
        store::run_get(&r.bus, &gone.id)
            .await
            .unwrap()
            .is_some_and(|s| s.status == BuildStatus::Stopped)
    })
    .await;
    for expected in [live, recent] {
        assert_eq!(
            store::run_get(&r.bus, &expected.id).await.unwrap(),
            Some(expected)
        );
    }
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn short_sleep_finishes_each_build_step_once_under_the_original_lease() {
    use hgl_ai_bus::power::PowerEvent;
    let Some(r) = Rig::start_with(Opts {
        can_sleep: true,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    // A confined step writes only inside its job: keep the trace and the release
    // signal in the job's build directory, which the job removes when it ends. The job
    // checks out in its build slot.
    let recipe = r#"repo = "demo"
[[step]]
name = "first"
run = 'echo first >> "$HGL_AI_BUILD_DIR/trace"; while [ ! -e "$HGL_AI_BUILD_DIR/release" ]; do sleep 0.05; done; echo finished >> "$HGL_AI_BUILD_DIR/trace"'
memcap_gb = 1
time = "2m"
[[step]]
name = "second"
run = '''
test "$(cat "$HGL_AI_BUILD_DIR/trace")" = "$(printf 'first\nfinished')" || exit 1
echo second >> "$HGL_AI_BUILD_DIR/trace"
'''
memcap_gb = 1
time = "2m"
"#;
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let j = r.job("20261127-140000-aaaabc", &r.heads[0]);
    r.send(&j).await;
    let slots = r.root.join("work/builder/cargo-cache").join(mine());
    let build = || {
        std::fs::read_dir(&slots)
            .ok()?
            .flatten()
            .next()
            .map(|e| e.path().join("build"))
    };
    let trace = || {
        build()
            .and_then(|b| std::fs::read_to_string(b.join("trace")).ok())
            .unwrap_or_default()
    };
    // A watchdog: the first word waits for a lane's start, which on a macOS session lane
    // provisions its rustup home (BUILD-19).
    let wait = async |word: &str| {
        tokio::time::timeout(Duration::from_secs(120), async {
            while !trace().contains(word) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
    };
    wait("first").await;
    let lease = r.bus.lock_get("builder.lab1").await.unwrap().unwrap();
    assert!(
        !r.lane
            .power_event(&r.bus, PowerEvent::Sleep)
            .await
            .unwrap()
            .awake()
    );
    std::fs::write(build().unwrap().join("release"), "").unwrap();
    wait("finished").await;
    assert!(
        r.bus
            .lock_take_over("builder.lab1", "other", &lease.holder)
            .await
            .is_err()
    );
    assert_eq!(trace(), "first\nfinished\n");
    assert!(
        r.lane
            .power_event(&r.bus, PowerEvent::Wake)
            .await
            .unwrap()
            .awake()
    );
    // Both steps ran, in order, and passed; `second` passes only if it runs
    // once, after one full run of `first`.
    let receipt = r.receipt(&j.id).await;
    assert_eq!(receipt.status, BuildStatus::Pass);
    let steps: Vec<_> = receipt
        .steps
        .iter()
        .map(|s| (s.name.as_str(), s.status))
        .collect();
    assert_eq!(
        steps,
        [
            ("first", hgl_ai_proto::build::StepStatus::Pass),
            ("second", hgl_ai_proto::build::StepStatus::Pass)
        ]
    );
    assert_eq!(r.bus.lock_get("builder.lab1").await.unwrap(), Some(lease));
    r.stop().await;
}

/// Wait for `cond` with a generous watchdog (no timing assertion).
async fn until<F: std::future::Future<Output = bool>>(what: &str, mut cond: impl FnMut() -> F) {
    let deadline = Instant::now() + WATCHDOG;
    while !cond().await {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Run an event-driven wait under the rig's [`WATCHDOG`] hang guard.
async fn watchdog<T>(what: &str, fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(WATCHDOG, fut)
        .await
        .unwrap_or_else(|_| panic!("{what}"))
}

/// The writes to one hub key, each judged as delivered and in order: a value a later write
/// replaces before the test looks is still seen (hgl-ai#1939).
struct KeyWatch(async_nats::jetstream::kv::Watch);

impl KeyWatch {
    /// The first value written that `judge` accepts (`Some`). A checkout and a step's
    /// process run at the host's pace, so the wait keeps the rig's [`WATCHDOG`], as a
    /// receipt does; `judge` panics on a value that rules the wait out.
    async fn until<T>(&mut self, what: &str, mut judge: impl FnMut(&[u8]) -> Option<T>) -> T {
        use futures::StreamExt as _;
        let seen = async {
            while let Some(entry) = self.0.next().await {
                let entry = entry.unwrap();
                if entry.operation != async_nats::jetstream::kv::Operation::Put {
                    continue;
                }
                if let Some(found) = judge(&entry.value) {
                    return found;
                }
            }
            panic!("{what}: the watch ended");
        };
        watchdog(what, seen).await
    }

    /// The first run record whose step is running; a run that ends first fails at once.
    async fn step_running(&mut self) {
        self.until("the step did not start", |value| {
            let s: hgl_ai_proto::build::Summary = serde_json::from_slice(value).unwrap();
            if s.steps.iter().any(|x| x.status.as_str() == "running") {
                return Some(());
            }
            assert!(!s.status.is_final(), "the run ended first: {s:?}");
            None
        })
        .await;
    }

    /// The first builder record accepted by `judge`.
    async fn builder<T>(
        &mut self,
        what: &str,
        mut judge: impl FnMut(&BuilderRecord) -> Option<T>,
    ) -> T {
        self.until(what, |value| {
            let b: BuilderRecord = serde_json::from_slice(value).unwrap();
            judge(&b)
        })
        .await
    }
    /// The first run summary accepted by `judge`.
    async fn run<T>(
        &mut self,
        what: &str,
        mut judge: impl FnMut(&hgl_ai_proto::build::Summary) -> Option<T>,
    ) -> T {
        self.until(what, |value| {
            let s: hgl_ai_proto::build::Summary = serde_json::from_slice(value).unwrap();
            judge(&s)
        })
        .await
    }
}

/// The rig's watchdog for a wait on the builder: a receipt, a condition, a run record.
const WATCHDOG: Duration = Duration::from_secs(60);

/// The recipe of the handover tests: `long` waits for a file, `quick` does not; both
/// log the SDK prefix the builder gives them and the build id, one line per run.
fn handover_recipe(root: &Path) -> String {
    let marks = root.join("marks");
    let go = root.join("go");
    format!(
        "repo = \"demo\"\n\
         [[step]]\nname = \"long\"\nneeds = [\"sdk:demo\"]\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"long $HGL_AI_BUILD_ID $HGL_SDK_DEMO\\\" >> {m} && while [ ! -e {g} ]; do sleep 0.1; done && test -f f.txt\"\n\
         [[step]]\nname = \"quick\"\nneeds = [\"sdk:demo\"]\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"quick $HGL_AI_BUILD_ID $HGL_SDK_DEMO\\\" >> {m} && test -f f.txt\"\n",
        m = marks.display(),
        g = go.display(),
    )
}

struct GoOnDrop(PathBuf);

impl Drop for GoOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "");
    }
}

#[test]
fn handover_go_is_written_on_panic() {
    let tmp = tempfile::tempdir().unwrap();
    let go = tmp.path().join("go");
    let panicked = std::panic::catch_unwind(|| {
        let _go = GoOnDrop(go.clone());
        panic!("release the fake remote");
    });
    assert!(panicked.is_err());
    assert!(go.is_file(), "the fake remote was not released");
}

fn marks(r: &Rig) -> Vec<String> {
    std::fs::read_to_string(r.root.join("marks"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// The job directories run `id` holds, from this host's run registry.
fn job_dirs(r: &Rig, id: &str) -> Vec<String> {
    let path = r.root.join("work/builder/logs/lab1.live").join(id);
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter(|l| !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// hgl-ai#1122, the issue's proof: with a long build running, the builder's configuration
/// changes (`[builder.sdk]`) and it hands over. The running build finishes and passes in
/// the outgoing process; a build queued during the handover runs on the incoming one with
/// the new configuration, beside it (both within `concurrency` 2); the label is `active`
/// throughout and its record names the outgoing builder while it finishes; no job runs
/// twice, and the two, builds of one change, use different build slots (hgl-ai#1064):
/// the incoming builder never takes the slot the outgoing one holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_handover_keeps_the_label_active_and_each_job_on_one_process() {
    let Some(mut r) = Rig::start_with(Opts {
        concurrency: Some(2),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let (old, new) = (r.root.join("sdk-old"), r.root.join("sdk-new"));
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(&new).unwrap();
    // The outgoing builder was started with the old prefix; restart it so it has one.
    r.halt().await;
    let mut cfg = r.cfg.clone();
    cfg.builder
        .sdk
        .insert("demo".into(), old.display().to_string());
    let (stop, hup, outgoing) = r.incoming(&cfg, None);
    r.stop = stop;
    r.hup = hup;
    r.svc = Some(outgoing);
    store::recipe_put(&r.bus, &handover_recipe(&r.root), None)
        .await
        .unwrap();

    let mut long = r.job("20261205-090000-aaaaaa", &r.heads[0]);
    long.steps = Some(vec!["long".into()]);
    long.issue = 7;
    send_pr(&r, &long).await;
    until("the long build did not start", || async {
        marks(&r).iter().any(|m| m.starts_with("long "))
    })
    .await;
    // It checks out in a build slot, not under `jobs/`: the slot's lock keeps it.
    assert_eq!(job_dirs(&r, &long.id), Vec::<String>::new());

    // The new configuration, in the incoming builder, which waits for the label.
    let mut next = r.cfg.clone();
    next.builder
        .sdk
        .insert("demo".into(), new.display().to_string());
    let (in_stop, _in_hup, incoming) = r.incoming(&next, None);
    let _ = r.hup.send(true);
    until("the incoming builder did not take the label", || async {
        r.bus
            .builders()
            .await
            .unwrap()
            .iter()
            .any(|b| b.outgoing.as_ref().is_some_and(|o| o.jobs == 1))
    })
    .await;

    let mut quick = r.job("20261205-090001-bbbbbb", &r.heads[1]);
    quick.steps = Some(vec!["quick".into()]);
    quick.issue = 7;
    send_pr(&r, &quick).await;
    let mut states = Vec::new();
    let quick_done = r.receipt(&quick.id).await;
    assert_eq!(quick_done.status, BuildStatus::Pass, "{quick_done:?}");
    for b in r.bus.builders().await.unwrap() {
        states.push(b.state.clone());
        assert!(b.busy <= b.slots, "{b:?}");
    }
    // Queued during the handover: the incoming builder ran it, beside the long one.
    let m = marks(&r);
    assert!(
        m.contains(&format!("quick {} {}", quick.id, new.display())),
        "{m:?}"
    );
    assert!(
        !m.iter()
            .any(|l| l.starts_with("long ") && l.ends_with(&*new.display().to_string())),
        "{m:?}"
    );
    assert!(
        r.svc.as_ref().is_some_and(|h| !h.is_finished()),
        "the outgoing builder still runs"
    );
    // The same change: the incoming build neither reused nor removed the slot the
    // outgoing one holds, which still has the first head checked out.
    let slots = r.root.join("work/builder/cargo-cache").join(mine());
    let mut heads: Vec<String> = std::fs::read_dir(&slots)
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path().join("src/f.txt")).unwrap())
        .collect();
    heads.sort();
    assert_eq!(heads, ["one\n", "two\n"]);

    std::fs::write(r.root.join("go"), "").unwrap();
    let long_done = r.receipt(&long.id).await;
    assert_eq!(long_done.status, BuildStatus::Pass, "{long_done:?}");
    let ended = tokio::time::timeout(Duration::from_secs(60), r.svc.take().unwrap())
        .await
        .expect("the outgoing builder ends once its builds are done");
    assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
    until(
        "the incoming builder still names an outgoing one",
        || async {
            r.bus
                .builders()
                .await
                .unwrap()
                .iter()
                .any(|b| b.label == "lab1" && b.outgoing.is_none())
        },
    )
    .await;
    for b in r.bus.builders().await.unwrap() {
        states.push(b.state.clone());
    }
    assert!(states.iter().all(|s| s == "active"), "{states:?}");

    // Each job ran once, in one process, in its own slot.
    let m = marks(&r);
    assert_eq!(
        m.iter().filter(|l| l.contains(&long.id)).count(),
        1,
        "{m:?}"
    );
    assert_eq!(
        m.iter().filter(|l| l.contains(&quick.id)).count(),
        1,
        "{m:?}"
    );
    assert!(
        m.contains(&format!("long {} {}", long.id, old.display())),
        "{m:?}"
    );
    let _ = in_stop.send(true);
    let stopped = tokio::time::timeout(Duration::from_secs(60), incoming)
        .await
        .unwrap();
    assert!(matches!(stopped, Ok(Ok(()))), "{stopped:?}");
}

/// hgl-ai#1122 item 7: at the handover deadline the outgoing builder stops its running
/// build, which ends `stopped` (the sender may run it again), and the builder ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_handover_deadline_stops_the_outgoing_builds() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    let sdk = r.root.join("sdk-old");
    std::fs::create_dir_all(&sdk).unwrap();
    r.halt().await;
    let mut cfg = r.cfg.clone();
    cfg.builder
        .sdk
        .insert("demo".into(), sdk.display().to_string());
    let (stop, hup, outgoing) = r.incoming(&cfg, Some(Duration::from_secs(1)));
    r.stop = stop;
    r.hup = hup;
    r.svc = Some(outgoing);
    store::recipe_put(&r.bus, &handover_recipe(&r.root), None)
        .await
        .unwrap();
    let mut long = r.job("20261205-091000-cccccc", &r.heads[0]);
    long.steps = Some(vec!["long".into()]);
    r.send(&long).await;
    until("the long build did not start", || async {
        marks(&r).iter().any(|m| m.starts_with("long "))
    })
    .await;
    let _ = r.hup.send(true);
    let s = r.receipt(&long.id).await;
    assert_eq!(s.status, BuildStatus::Stopped, "{s:?}");
    assert!(
        s.reason
            .as_deref()
            .is_some_and(|w| w.contains("handover deadline")),
        "{s:?}"
    );
    let ended = tokio::time::timeout(Duration::from_secs(60), r.svc.take().unwrap())
        .await
        .unwrap();
    assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
    assert_eq!(
        r.bus
            .builders()
            .await
            .unwrap()
            .iter()
            .filter(|b| b.label == "lab1")
            .map(|b| b.state.as_str())
            .collect::<Vec<_>>(),
        ["active"],
        "the label stays active for the incoming builder"
    );
}

/// hgl-ai#1408: the remote answers SSH but fails to establish its owner marker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_remote_takeover_keeps_the_local_lane_running() {
    let Some(r) = Rig::start_with(Opts {
        remote: true,
        block_remote_owner: true,
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let previous = r.job("20261208-115900-dddddd", &r.heads[0]);
    let mut orphan = hgl_ai_build::request::queued(&previous, &r.lane.record());
    orphan.host = "win1".into();
    orphan.proxy = Some("lab1".into());
    orphan.platform = hgl_ai_proto::build::Platform::Windows;
    orphan.executor = "ssh".into();
    orphan.status = BuildStatus::Running;
    store::run_put(&r.bus, &orphan).await.unwrap();
    let started = r.root.join("started");
    let finish = r.root.join("finish");
    let recipe = format!(
        "repo = \"demo\"\n\
         [[step]]\nname = \"long\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"touch '{started}' && while [ ! -e '{finish}' ]; do sleep 0.1; done\"\n\
         [[step]]\nname = \"quick\"\nmemcap_gb = 1\ntime = \"2m\"\nrun = \"test -f f.txt\"\n",
        started = started.display(),
        finish = finish.display()
    );
    store::recipe_put(&r.bus, &recipe, None).await.unwrap();
    let mut local = r.job("20261208-120000-aaaaaa", &r.heads[0]);
    local.steps = Some(vec!["long".into()]);
    r.send(&local).await;
    until("the local build to start", || async { started.exists() }).await;

    std::fs::remove_file(r.root.join("winbox/down")).unwrap();
    until("the remote takeover failure to be published", || async {
        r.bus.builders().await.unwrap().iter().any(|b| {
            b.label == "win1"
                && !b.reachable
                && b.reason.as_deref().is_some_and(|why| {
                    why.contains("remote takeover failed: creating remote owner marker")
                })
        })
    })
    .await;
    assert_eq!(
        store::run_get(&r.bus, &orphan.id).await.unwrap(),
        Some(orphan.clone())
    );
    std::fs::write(&finish, "").unwrap();
    let s = r.receipt(&local.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");

    let mut next = r.job("20261208-120001-bbbbbb", &r.heads[1]);
    next.steps = Some(vec!["quick".into()]);
    r.send(&next).await;
    let s = r.receipt(&next.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");

    // With the same service still up, the next successful retry takes the queued job.
    let mut remote = r.job("20261208-120002-cccccc", &r.heads[1]);
    remote.steps = Some(vec!["quick".into()]);
    r.send_to(&remote, "builder-win1").await;
    std::fs::remove_file(r.root.join("remote/owner")).unwrap();
    let s = r.receipt(&remote.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let stopped = store::run_get(&r.bus, &orphan.id).await.unwrap().unwrap();
    assert_eq!(stopped.status, BuildStatus::Stopped);
    assert_eq!(stopped.reason.as_deref(), Some("owner restarted"));
    until("the remote lane to report recovery", || async {
        r.bus
            .builders()
            .await
            .unwrap()
            .iter()
            .any(|b| b.label == "win1" && b.reachable && b.reason.is_none())
    })
    .await;
    r.stop().await;
}

/// hgl-ai#1122 review r6: a remote lane hands over too. Each process runs its own SSH
/// master: the incoming builder's connection neither closes the outgoing one's master
/// (its remote build goes on and passes) nor is closed when the outgoing builder ends
/// (a remote build after that still runs).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_lane_hands_over_with_its_own_ssh_master() {
    let Some(mut r) = Rig::start_with(Opts {
        remote: true,
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let go = r.root.join("go");
    let marks = r.root.join("marks");
    let recipe = format!(
        "repo = \"demo\"\n\
         [[step]]\nname = \"long\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"long $HGL_AI_BUILD_ID\\\" >> {m} && while [ ! -e {g} ]; do sleep 0.1; done && test -f f.txt\"\n\
         [[step]]\nname = \"quick\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"quick $HGL_AI_BUILD_ID\\\" >> {m} && test -f f.txt\"\n",
        m = marks.display(),
        g = go.display(),
    );
    // The outgoing builder, managed: restart the rig's service as one. Two slots on the
    // remote: one for the outgoing build, one for the incoming builder.
    r.halt().await;
    let mut cfg = r.cfg.clone();
    cfg.builder.remote[0].concurrency = 2;
    let mut win1 = r.watch_builder("win1").await;
    let (stop, hup, outgoing) = r.incoming(&cfg, None);
    r.stop = stop;
    r.hup = hup;
    r.svc = Some(outgoing);
    store::recipe_put(&r.bus, &recipe, None).await.unwrap();
    win1.builder("the remote lane did not connect", |b| {
        (b.reachable && b.ready()).then_some(())
    })
    .await;

    let mut long = r.job("20261205-120000-aaaaaa", &r.heads[0]);
    long.steps = Some(vec!["long".into()]);
    let mut long_run = r.watch_run(&long.id).await;
    r.send_to(&long, "builder-win1").await;
    long_run.step_running().await;
    until("the remote long build did not start", || async {
        std::fs::read_to_string(&marks).is_ok_and(|m| m.contains("long "))
    })
    .await;

    let (in_stop, _in_hup, incoming) = r.incoming(&cfg, None);
    let _ = r.hup.send(true);
    win1.builder("the incoming builder did not take the remote lane", |b| {
        (b.outgoing.is_some() && b.reachable).then_some(())
    })
    .await;
    let mut quick = r.job("20261205-120001-bbbbbb", &r.heads[1]);
    quick.steps = Some(vec!["quick".into()]);
    let mut quick_run = r.watch_run(&quick.id).await;
    r.send_to(&quick, "builder-win1").await;
    quick_run.step_running().await;
    let s = r.receipt(&quick.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");

    // The incoming builder's master left the outgoing one's session alone.
    std::fs::write(&go, "").unwrap();
    let s = r.receipt(&long.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let ended = tokio::time::timeout(Duration::from_secs(60), r.svc.take().unwrap())
        .await
        .unwrap();
    assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
    win1.builder(
        "the incoming builder did not promote the remote lane",
        |b| (!b.takeover_pending && b.outgoing.is_none() && b.reachable && b.ready()).then_some(()),
    )
    .await;

    // The outgoing builder closed its own master only.
    let mut after = r.job("20261205-120002-cccccc", &r.heads[1]);
    after.steps = Some(vec!["quick".into()]);
    let mut after_run = r.watch_run(&after.id).await;
    r.send_to(&after, "builder-win1").await;
    after_run.step_running().await;
    let s = r.receipt(&after.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let m = std::fs::read_to_string(&marks).unwrap();
    for id in [&long.id, &quick.id, &after.id] {
        assert_eq!(m.matches(id.as_str()).count(), 1, "{m}");
    }
    let _ = in_stop.send(true);
    let stopped = tokio::time::timeout(Duration::from_secs(60), incoming)
        .await
        .unwrap();
    assert!(matches!(stopped, Ok(Ok(()))), "{stopped:?}");
}

/// hgl-ai#1712: a remote lane of one slot hands over while its slot runs a build. The
/// label stays on the hub the whole drain, busy, naming the outgoing builder and written
/// afresh; a job sent meanwhile is accepted and queued, and the incoming builder runs it
/// once the outgoing one releases the slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_one_slot_remote_stays_registered_while_the_outgoing_builder_drains() {
    let Some(mut r) = Rig::start_with(Opts {
        remote: true,
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let (go, marks) = (r.root.join("go"), r.root.join("marks"));
    let release = GoOnDrop(go.clone());
    let recipe = format!(
        "repo = \"demo\"\n\
         [[step]]\nname = \"long\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"long $HGL_AI_BUILD_ID\\\" >> {m} && while [ ! -e {g} ]; do sleep 0.1; done && test -f f.txt\"\n\
         [[step]]\nname = \"quick\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"quick $HGL_AI_BUILD_ID\\\" >> {m} && test -f f.txt\"\n",
        m = marks.display(),
        g = go.display(),
    );
    r.halt().await;
    let mut cfg = r.cfg.clone();
    cfg.builder.remote[0].concurrency = 1;
    let (stop, hup, outgoing) = r.incoming(&cfg, None);
    r.stop = stop;
    r.hup = hup;
    r.svc = Some(outgoing);
    store::recipe_put(&r.bus, &recipe, None).await.unwrap();
    let win1 = || async {
        r.bus
            .builders()
            .await
            .unwrap()
            .into_iter()
            .find(|b| b.label == "win1")
    };
    until("the remote lane did not connect", || async {
        win1().await.is_some_and(|b| b.reachable)
    })
    .await;

    let mut long = r.job("20261211-110000-aaaaaa", &r.heads[0]);
    long.steps = Some(vec!["long".into()]);
    r.send_to(&long, "builder-win1").await;
    until("the remote long build did not start", || async {
        std::fs::read_to_string(&marks).is_ok_and(|m| m.contains("long "))
    })
    .await;

    let (in_stop, _in_hup, incoming) = r.incoming(&cfg, None);
    let _ = r.hup.send(true);
    until(
        "the incoming builder did not take the remote lane",
        || async { win1().await.is_some_and(|b| b.outgoing.is_some()) },
    )
    .await;

    // A job for the remote during the drain is accepted and waits for the slot.
    let mut quick = r.job("20261211-110001-bbbbbb", &r.heads[1]);
    quick.steps = Some(vec!["quick".into()]);
    r.send_to(&quick, "builder-win1").await;
    until("the job sent during the drain was not queued", || async {
        store::run_get(&r.bus, &quick.id)
            .await
            .unwrap()
            .is_some_and(|s| s.status == BuildStatus::Queued)
    })
    .await;

    // The drain goes on: the label stays registered, busy with the outgoing build, and
    // its record is written afresh (a record left unwritten expires from the hub).
    let first = win1()
        .await
        .expect("the remote left the hub during the drain");
    for _ in 0..20 {
        let b = win1()
            .await
            .expect("the remote left the hub during the drain");
        assert_eq!(b.state, "active", "{b:?}");
        assert_eq!(
            b.outgoing.as_ref().map(|o| o.jobs),
            Some(1),
            "the outgoing build is not shown: {b:?}"
        );
        assert_eq!((b.busy, b.slots), (1, 1), "{b:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    until(
        "the remote's record is not written during the drain",
        || async {
            win1()
                .await
                .is_some_and(|b| b.updated_at > first.updated_at)
        },
    )
    .await;
    assert!(
        !std::fs::read_to_string(&marks).unwrap().contains("quick "),
        "the queued job started beside the outgoing build in a one-slot lane"
    );

    // The outgoing builder releases the slot; the incoming one runs the queued job.
    drop(release);
    let s = r.receipt(&long.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let s = r.receipt(&quick.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let ended = tokio::time::timeout(Duration::from_secs(60), r.svc.take().unwrap())
        .await
        .unwrap();
    assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
    until(
        "the incoming builder still names an outgoing one",
        || async {
            win1()
                .await
                .is_some_and(|b| b.outgoing.is_none() && b.reachable)
        },
    )
    .await;
    let m = std::fs::read_to_string(&marks).unwrap();
    for id in [&long.id, &quick.id] {
        assert_eq!(m.matches(id.as_str()).count(), 1, "{m}");
    }
    let _ = in_stop.send(true);
    let stopped = tokio::time::timeout(Duration::from_secs(60), incoming)
        .await
        .unwrap();
    assert!(matches!(stopped, Ok(Ok(()))), "{stopped:?}");
}

/// hgl-ai#1712, the issue's proof: the incoming builder runs a build under the outgoing
/// builder's adopted marker; when the outgoing builder ends, its promotion to its own
/// marker waits for that build. Meanwhile the label stays on the hub, reachable and
/// busy, its record written afresh, and a job sent then queues and runs once promoted.
/// Before the fix the heartbeat waited on the build, so the record went unwritten for the
/// whole build and expired from the hub.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_promotion_waiting_for_an_adopted_build_keeps_the_remote_registered() {
    let Some(mut r) = Rig::start_with(Opts {
        remote: true,
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let (go, go2, marks) = (r.root.join("go"), r.root.join("go2"), r.root.join("marks"));
    let (release, release2) = (GoOnDrop(go.clone()), GoOnDrop(go2.clone()));
    let recipe = format!(
        "repo = \"demo\"\n\
         [[step]]\nname = \"long\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"long $HGL_AI_BUILD_ID\\\" >> {m} && while [ ! -e {g} ]; do sleep 0.1; done && test -f f.txt\"\n\
         [[step]]\nname = \"long2\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"long2 $HGL_AI_BUILD_ID\\\" >> {m} && while [ ! -e {g2} ]; do sleep 0.1; done && test -f f.txt\"\n\
         [[step]]\nname = \"quick\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"quick $HGL_AI_BUILD_ID\\\" >> {m} && test -f f.txt\"\n",
        m = marks.display(),
        g = go.display(),
        g2 = go2.display(),
    );
    r.halt().await;
    let mut cfg = r.cfg.clone();
    cfg.builder.remote[0].concurrency = 2;
    let mut win1 = r.watch_builder("win1").await;
    let (stop, hup, outgoing) = r.incoming(&cfg, None);
    r.stop = stop;
    r.hup = hup;
    r.svc = Some(outgoing);
    store::recipe_put(&r.bus, &recipe, None).await.unwrap();
    let has = |what: &'static str| {
        let marks = marks.clone();
        move || {
            let marks = marks.clone();
            async move { std::fs::read_to_string(&marks).is_ok_and(|m| m.contains(what)) }
        }
    };
    win1.builder("the remote lane did not connect", |b| {
        (b.reachable && b.ready()).then_some(())
    })
    .await;
    let mut long = r.job("20261211-111000-aaaaaa", &r.heads[0]);
    long.steps = Some(vec!["long".into()]);
    let mut long_run = r.watch_run(&long.id).await;
    r.send_to(&long, "builder-win1").await;
    long_run.step_running().await;
    until("the outgoing build did not start", has("long ")).await;

    // The incoming builder adopts the outgoing marker and starts a build beside it.
    let (in_stop, _in_hup, incoming) = r.incoming(&cfg, None);
    let _ = r.hup.send(true);
    win1.builder("the incoming builder did not take the remote lane", |b| {
        (b.outgoing.is_some() && b.reachable).then_some(())
    })
    .await;
    let mut adopted = r.job("20261211-111001-bbbbbb", &r.heads[1]);
    adopted.steps = Some(vec!["long2".into()]);
    let mut adopted_run = r.watch_run(&adopted.id).await;
    r.send_to(&adopted, "builder-win1").await;
    adopted_run.step_running().await;
    until("the adopted build did not start", has("long2 ")).await;

    // The outgoing builder ends; the promotion waits for the adopted build.
    drop(release);
    let s = r.receipt(&long.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let ended = tokio::time::timeout(Duration::from_secs(60), r.svc.take().unwrap())
        .await
        .unwrap();
    assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
    win1.builder("the promotion did not wait for the adopted build", |b| {
        // The record says so explicitly: an outgoing builder gone from it alone may be
        // seen a heartbeat before the promotion starts, with a slot still free.
        (b.takeover_pending
            && b.outgoing.is_none()
            && b.waiting.is_none()
            && b.busy == 1
            && b.reachable
            && !b.ready()
            && b.reason.is_none())
        .then_some(())
    })
    .await;
    let mut queued_job = r.job("20261211-111002-cccccc", &r.heads[1]);
    queued_job.steps = Some(vec!["quick".into()]);
    let mut queued_run = r.watch_run(&queued_job.id).await;
    r.send_to(&queued_job, "builder-win1").await;
    let seen_updated_at = win1
        .builder("the job sent during the promotion did not queue", |b| {
            b.waiting
                .as_ref()
                .is_some_and(|w| w.reason.contains("remote takeover pending"))
                .then(|| b.updated_at.clone())
        })
        .await;
    let b = win1
        .builder(
            "the remote's record is not written during the promotion",
            |b| (b.updated_at > seen_updated_at).then(|| b.clone()),
        )
        .await;
    assert_eq!(
        (b.state.as_str(), b.busy, b.reachable, b.takeover_pending),
        ("active", 1, true, true),
        "{b:?}"
    );
    assert!(
        !std::fs::read_to_string(&marks).unwrap().contains("quick "),
        "a job started before the promotion"
    );

    // The adopted build ends; the lane promotes and runs the queued job.
    drop(release2);
    let s = r.receipt(&adopted.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    win1.builder("the remote did not promote after the adopted build", |b| {
        (!b.takeover_pending && b.outgoing.is_none() && b.reachable && b.ready()).then_some(())
    })
    .await;
    queued_run.step_running().await;
    let s = r.receipt(&queued_job.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let m = std::fs::read_to_string(&marks).unwrap();
    for id in [&long.id, &adopted.id, &queued_job.id] {
        assert_eq!(m.matches(id.as_str()).count(), 1, "{m}");
    }
    let _ = in_stop.send(true);
    let stopped = tokio::time::timeout(Duration::from_secs(60), incoming)
        .await
        .unwrap();
    assert!(matches!(stopped, Ok(Ok(()))), "{stopped:?}");
}

/// hgl-ai#1122 review r6: a remote build whose connection drops waits for the remote; when
/// the handover deadline comes first, it ends `stopped` with the steps it ran, and is not
/// returned to the inbox for the incoming builder to run again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_deadline_stops_a_remote_build_waiting_to_reconnect() {
    let Some(mut r) = Rig::start_with(Opts {
        remote: true,
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let (go, marks) = (r.root.join("go"), r.root.join("marks"));
    let release = GoOnDrop(go.clone());
    let recipe = format!(
        "repo = \"demo\"\n[[step]]\nname = \"long\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"long $HGL_AI_BUILD_ID\\\" >> {m} && while [ ! -e {g} ]; do sleep 0.1; done\"\n",
        m = marks.display(),
        g = go.display(),
    );
    r.halt().await;
    let cfg = r.cfg.clone();
    let mut win1 = r.watch_builder("win1").await;
    let (stop, hup, outgoing) = r.incoming(&cfg, Some(Duration::from_secs(1)));
    r.stop = stop;
    r.hup = hup;
    r.svc = Some(outgoing);
    store::recipe_put(&r.bus, &recipe, None).await.unwrap();
    win1.builder("the remote lane did not connect", |b| {
        (b.reachable && b.ready()).then_some(())
    })
    .await;
    let long = r.job("20261205-121000-dddddd", &r.heads[0]);
    let mut long_run = r.watch_run(&long.id).await;
    r.send_to(&long, "builder-win1").await;
    long_run.step_running().await;
    until("the remote build did not start", || async {
        std::fs::read_to_string(&marks).is_ok_and(|m| m.contains("long "))
    })
    .await;
    // The remote goes away mid-step; the build waits to reconnect.
    std::fs::write(r.root.join("winbox/down"), "").unwrap();
    win1.builder("the build did not lose its remote", |b| {
        (!b.reachable).then_some(())
    })
    .await;
    let _ = r.hup.send(true);
    let s = r.receipt(&long.id).await;
    assert_eq!(s.status, BuildStatus::Stopped, "{s:?}");
    assert!(
        s.reason
            .as_deref()
            .is_some_and(|w| w.contains("handover deadline")),
        "{s:?}"
    );
    assert_eq!(s.steps.len(), 1, "the steps it ran: {s:?}");
    let ended = tokio::time::timeout(Duration::from_secs(60), r.svc.take().unwrap())
        .await
        .unwrap();
    assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
    assert_eq!(
        std::fs::read_to_string(&marks)
            .unwrap()
            .matches(long.id.as_str())
            .count(),
        1
    );
    drop(release);
    until("the fake remote step did not end", || async {
        live(&r.root).is_empty()
    })
    .await;
}

/// hgl-ai#1122 review r6: `build shell` borrows the master `<label>.sock` links to. After
/// a handover the link names the incoming builder's master; an outage that makes both
/// builders reconnect, and the outgoing builder's end, leave it there; a borrower connects
/// through it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_borrowers_link_follows_the_lane_owner() {
    use hgl_ai_build::exec::ssh::{Conn, Dialect};
    let Some(mut r) = Rig::start_with(Opts {
        remote: true,
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let (go, marks) = (r.root.join("go"), r.root.join("marks"));
    let recipe = format!(
        "repo = \"demo\"\n[[step]]\nname = \"long\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"long $HGL_AI_BUILD_ID\\\" >> {m} && while [ ! -e {g} ]; do sleep 0.1; done && test -f f.txt\"\n",
        m = marks.display(),
        g = go.display(),
    );
    r.halt().await;
    let mut cfg = r.cfg.clone();
    cfg.builder.remote[0].concurrency = 2;
    let mut win1_watch = r.watch_builder("win1").await;
    let (stop, hup, outgoing) = r.incoming(&cfg, None);
    r.stop = stop;
    r.hup = hup;
    r.svc = Some(outgoing);
    store::recipe_put(&r.bus, &recipe, None).await.unwrap();
    let state = r.root.join("winbox");
    // What `build shell` borrows: the link, wherever the socket directory puts it.
    let shell = Conn::borrowed(
        "win1",
        &state.display().to_string(),
        fake_ssh(),
        &r.socket_path,
        Dialect::Posix,
    )
    .unwrap();
    let link = shell.socket().to_path_buf();
    assert!(!link.as_os_str().is_empty(), "a borrower has a link to use");
    win1_watch
        .builder("the remote lane did not connect", |b| {
            (b.reachable && b.ready()).then_some(())
        })
        .await;
    until("the outgoing master is not linked", || async {
        std::fs::read_link(&link).is_ok_and(|t| t.exists())
    })
    .await;
    let outgoing_socket = std::fs::read_link(&link).unwrap();

    let long = r.job("20261205-130000-aaaaaa", &r.heads[0]);
    let mut long_run = r.watch_run(&long.id).await;
    r.send_to(&long, "builder-win1").await;
    long_run.step_running().await;
    until("the remote build did not start", || async {
        std::fs::read_to_string(&marks).is_ok_and(|m| m.contains("long "))
    })
    .await;
    let (in_stop, _in_hup, incoming) = r.incoming(&cfg, None);
    let _ = r.hup.send(true);
    until("the link does not name the incoming master", || async {
        std::fs::read_link(&link).is_ok_and(|t| t != outgoing_socket && t.exists())
    })
    .await;
    let incoming_socket = std::fs::read_link(&link).unwrap();

    // An outage: both masters end; both builders reconnect, each on its own socket, in
    // whatever order.
    let master = |p: &std::path::Path| std::fs::read_to_string(p).unwrap_or_default();
    let (old_out, old_in) = (master(&outgoing_socket), master(&incoming_socket));
    std::fs::write(state.join("down"), "").unwrap();
    until("the masters did not end", || async {
        !outgoing_socket.exists() && !incoming_socket.exists()
    })
    .await;
    win1_watch
        .builder("the outage was not observed", |b| {
            (!b.reachable).then_some(())
        })
        .await;
    std::fs::remove_file(state.join("down")).unwrap();
    until("both builders did not reconnect", || async {
        let (out, inc) = (master(&outgoing_socket), master(&incoming_socket));
        !out.is_empty() && out != old_out && !inc.is_empty() && inc != old_in
    })
    .await;
    win1_watch
        .builder("the incoming builder is not reachable again", |b| {
            b.reachable.then_some(())
        })
        .await;
    assert_eq!(std::fs::read_link(&link).unwrap(), incoming_socket);

    std::fs::write(&go, "").unwrap();
    let s = r.receipt(&long.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let ended = tokio::time::timeout(Duration::from_secs(60), r.svc.take().unwrap())
        .await
        .unwrap();
    assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
    assert_eq!(std::fs::read_link(&link).unwrap(), incoming_socket);
    assert!(incoming_socket.exists(), "the incoming master still runs");

    // A borrower (`build shell`) uses the incoming master.
    assert!(
        shell
            .opts()
            .iter()
            .any(|o| *o == *format!("ControlPath={}", link.display())),
        "{:?}",
        shell.opts()
    );
    shell.connect().unwrap();

    let _ = in_stop.send(true);
    let stopped = tokio::time::timeout(Duration::from_secs(60), incoming)
        .await
        .unwrap();
    assert!(matches!(stopped, Ok(Ok(()))), "{stopped:?}");
    // The link itself, not what it names (that goes with the master either way).
    assert_eq!(
        std::fs::symlink_metadata(&link).map_err(|e| e.kind()).err(),
        Some(std::io::ErrorKind::NotFound),
        "the owner removed its link at its end"
    );
}

/// hgl-ai#1488: an owned SSH connection whose control socket disappears while its
/// master process is still tearing down (and the remote already answers a fresh direct
/// session) still reports `lost_since` true so the step retries instead of exiting 255.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_since_detects_missing_control_socket_while_master_exits() {
    use hgl_ai_build::exec::ssh::{Conn, Dialect};
    let tmp = tempfile::Builder::new().prefix("hbr").tempdir().unwrap();
    let state = tmp.path().join("winbox");
    std::fs::create_dir_all(&state).unwrap();
    let (_sock_tmp, sock_dir) = short::socket_tempdir("win1");
    let conn = Conn::new(
        "win1",
        &state.display().to_string(),
        fake_ssh(),
        &sock_dir,
        Dialect::Posix,
    )
    .unwrap();
    conn.connect().unwrap();
    let g = conn.generation();
    assert!(!conn.lost_since(g));

    // Remove the control socket while the master child is still alive and `down` is
    // absent (so a direct `answers()` probe succeeds).
    std::fs::remove_file(conn.socket()).unwrap();
    assert!(
        conn.lost_since(g),
        "removed control socket must mark the session lost before the master exits"
    );
    conn.close();
}

/// The queue tests' recipe: `long` waits for `go`, `quick` does not; each logs its build
/// id, one line per run, in the order they ran.
fn queue_recipe(root: &Path) -> String {
    format!(
        "repo = \"demo\"\n\
         [[step]]\nname = \"long\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"long $HGL_AI_BUILD_ID\\\" >> {m} && while [ ! -e {g} ]; do sleep 0.1; done && echo \\\"long-end $HGL_AI_BUILD_ID\\\" >> {m} && test -f f.txt\"\n\
         [[step]]\nname = \"quick\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"quick $HGL_AI_BUILD_ID\\\" >> {m} && test -f f.txt\"\n",
        m = root.join("marks").display(),
        g = root.join("go").display(),
    )
}

fn step_job(r: &Rig, id: &str, step: &str) -> BuildJob {
    let mut j = r.job(id, &r.heads[1]);
    j.steps = Some(vec![step.into()]);
    j
}

/// The hub's queued record of `id`: its place and why it waits.
async fn queued(r: &Rig, id: &str) -> Option<(u32, String)> {
    let s = store::run_get(&r.bus, id).await.unwrap()?;
    (s.status == BuildStatus::Queued).then_some((s.queue_position?, s.reason?))
}

/// The builder record's count of jobs waiting, and why.
async fn waiting(r: &Rig) -> Option<(u32, String)> {
    r.bus
        .builders()
        .await
        .unwrap()
        .into_iter()
        .find(|b| b.label == "lab1")
        .and_then(|b| b.waiting)
        .map(|w| (w.jobs, w.reason))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_sweeps_only_expired_unclaimed_bundles() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    let root = r.root.join("work/snapshots");
    std::fs::create_dir_all(&root).unwrap();
    let expired = root.join("20261211-150000-aaaaaa.bundle");
    let recent = root.join("20261211-150001-bbbbbb.bundle");
    let unrelated = root.join("other.bundle");
    let stale = root.join("20261211-150002-cccccc.bundle");
    let retained = root.join("20261211-150003-dddddd.bundle");
    for path in [&expired, &unrelated, &stale, &retained] {
        std::fs::File::create(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
    }
    std::fs::write(&recent, "recent").unwrap();

    // Both queued records survive. Only the second delivery can return
    // after a restart, even though neither was acknowledged.
    let mut former = r.bus.inbox(&r.lane.inbox).await.unwrap();
    let mut deliveries = Vec::new();
    for path in [&stale, &retained] {
        let id = path.file_stem().unwrap().to_str().unwrap();
        let job = worktree_job(&r, id, &r.heads[1], &path.canonicalize().unwrap());
        send_pr(&r, &job).await;
        let d = former
            .fetch(1, Duration::from_secs(60))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(d.note.body.contains(id));
        let mut summary = hgl_ai_build::request::queued(&job, &r.lane.record());
        summary.queue_position = Some(1);
        assert!(
            store::run_put_queued(&r.bus, &summary, &job, d.seq)
                .await
                .unwrap()
        );
        deliveries.push(d);
    }
    r.age_out_notes_below(deliveries[1].seq).await;
    let ids = r.bus.builder_snapshot_ids(&r.lane.inbox).await.unwrap();
    assert_eq!(
        ids.into_iter().collect::<Vec<_>>(),
        ["20261211-150003-dddddd"]
    );
    drop(deliveries);
    drop(former);
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    until("an unclaimed expired bundle remained", || async {
        !expired.exists() && !stale.exists()
    })
    .await;
    assert!(recent.exists() && unrelated.exists() && retained.exists());
    assert_eq!(
        store::run_get(&r.bus, "20261211-150002-cccccc")
            .await
            .unwrap()
            .unwrap()
            .status,
        BuildStatus::Queued
    );
    r.stop().await;
}

/// A registered outgoing slot may still be waiting for its admission CAS
/// when its successor reads the inbox. Delay visibility of that record until
/// the successor has ranked the repeat. No pass window can rescue a miss.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handover_attaches_a_held_job_when_the_outgoing_admission_appears() {
    late_admission(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_leader_ends_while_another_outgoing_slot_keeps_draining() {
    late_admission(true).await;
}

async fn late_admission(two_slots: bool) {
    use hgl_ai_proto::build::ADMISSION_PREFIX;
    let Some(r) = Rig::start_with(Opts {
        dedupe: true,
        concurrency: Some(if two_slots { 2 } else { 1 }),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let go = r.root.join("go");
    let _release = GoOnDrop(go.clone());
    let hold = r.root.join("release-other");
    let _unblock = GoOnDrop(hold.clone());
    let recipe = format!(
        "{}\n[[step]]\nname='other'\nmemcap_gb=1\ntime='2m'\nrun='touch {} && while [ ! -e {} ]; do sleep 0.1; done'\n",
        queue_recipe(&r.root),
        r.root.join("holding").display(),
        hold.display()
    );
    store::recipe_put(&r.bus, &recipe, None).await.unwrap();
    until("the lane did not probe git", || async {
        r.lane.record().toolchains.contains_key("git")
    })
    .await;
    let leader = step_job(&r, "20261211-140000-aaaaaa", "long");
    r.send(&leader).await;
    until("the outgoing step did not start", || async {
        marks(&r).len() == 1
    })
    .await;
    let keys = r.bus.build_keys(ADMISSION_PREFIX).await.unwrap();
    assert_eq!(keys.len(), 1);
    let key = &keys[0];
    let record = r.bus.build_get(key).await.unwrap().unwrap();
    r.bus.build_del(key).await.unwrap();
    let mut other = step_job(&r, "20261211-140002-cccccc", "other");
    if two_slots {
        other.head = r.heads[0].clone();
        r.send(&other).await;
        until("second step did not start", || async {
            r.root.join("holding").exists()
        })
        .await;
    }

    let mut cfg = r.cfg.clone();
    cfg.builder.reuse_pass_hours = 0;
    let (stop, _hup, incoming) = r.incoming(&cfg, None);
    let _ = r.hup.send(true);
    until("the incoming builder did not take the label", || async {
        r.bus
            .builders()
            .await
            .unwrap()
            .iter()
            .any(|b| b.outgoing.is_some() && b.toolchains.contains_key("git"))
    })
    .await;
    let repeat = step_job(&r, "20261211-140001-bbbbbb", "long");
    r.send(&repeat).await;
    until("the incoming builder did not rank the repeat", || async {
        queued(&r, &repeat.id)
            .await
            .is_some_and(|p| p.1.contains("outgoing PID"))
    })
    .await;
    r.bus.build_put(key, &record.value).await.unwrap();
    if !two_slots {
        until("the repeat stayed in the queue after admission", || async {
            store::run_get(&r.bus, &repeat.id)
                .await
                .unwrap()
                .is_some_and(|s| {
                    s.status == BuildStatus::Running
                        && s.reason.is_some_and(|why| why.contains(&leader.id))
                })
        })
        .await;
    }
    // With two slots, let this leader finish without waiting for a poll.
    std::fs::write(go, "").unwrap();
    assert_eq!(r.receipt(&leader.id).await.status, BuildStatus::Pass);
    let repeated = r.receipt(&repeat.id).await;
    assert_eq!(
        repeated.reused.as_ref().map(|x| x.from.as_str()),
        Some(leader.id.as_str()),
        "{repeated:?}"
    );
    assert_eq!(marks(&r).len(), 2);
    if two_slots {
        std::fs::write(hold, "").unwrap();
        assert_eq!(r.receipt(&other.id).await.status, BuildStatus::Pass);
    }
    let _ = stop.send(true);
    tokio::time::timeout(Duration::from_secs(60), incoming)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    r.stop().await;
}

/// A pass answers even while a different build fills the lane. Two fresh
/// requests for the same queued work get one place and one execution.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admission_precedes_queue_rank_and_slot_selection() {
    let Some(r) = Rig::start_with(Opts {
        dedupe: true,
        concurrency: Some(1),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    let go = r.root.join("go");
    let _release = GoOnDrop(go.clone());
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let mut host = r.watch_builder("lab1").await;
    host.builder("the lane did not probe git", |b| {
        b.toolchains.contains_key("git").then_some(())
    })
    .await;
    let first = step_job(&r, "20261211-120000-aaaaaa", "quick");
    r.send(&first).await;
    assert_eq!(r.receipt(&first.id).await.status, BuildStatus::Pass);
    let busy = step_job(&r, "20261211-120001-bbbbbb", "long");
    let mut busy_run = r.watch_run(&busy.id).await;
    r.send(&busy).await;
    busy_run.step_running().await;
    until("the slot was not filled", || async { marks(&r).len() == 2 }).await;
    let hit = step_job(&r, "20261211-120002-cccccc", "quick");
    r.send(&hit).await;
    assert_eq!(r.receipt(&hit.id).await.reused.unwrap().from, first.id);

    // A gate requested at Ready yields its place to later ordinary work.
    let mut ready = gate_job(&r, "20261211-120006-111111", &r.heads[1], mine());
    ready.at_ready = true;
    let mut ready_run = r.watch_run(&ready.id).await;
    send_pr(&r, &ready).await;
    ready_run
        .run("the gate did not queue", |s| {
            (s.status == BuildStatus::Queued && s.queue_position == Some(1)).then_some(())
        })
        .await;
    let mut leader = step_job(&r, "20261211-120003-dddddd", "quick");
    leader.keep_going = true;
    let mut follower = step_job(&r, "20261211-120004-eeeeee", "quick");
    follower.keep_going = true;
    follower.requester = "w2".into();
    let mut other = step_job(&r, "20261211-120005-ffffff", "quick");
    other.head = r.heads[0].clone();
    let mut leader_run = r.watch_run(&leader.id).await;
    let mut follower_run = r.watch_run(&follower.id).await;
    let mut other_run = r.watch_run(&other.id).await;
    for job in [&leader, &follower, &other] {
        r.send(job).await;
    }
    let expect_queued = |s: &hgl_ai_proto::build::Summary, pos: u32, handover: bool| {
        s.status == BuildStatus::Queued
            && s.queue_position == Some(pos)
            && s.reason
                .as_deref()
                .is_some_and(|why| !handover || why.contains("outgoing PID"))
    };
    let assert_queued_together = async |handover: bool| {
        let lp = queued(&r, &leader.id).await;
        assert!(
            lp.as_ref()
                .is_some_and(|p| p.0 == 1 && (!handover || p.1.contains("outgoing PID"))),
            "leader not ranked first: {lp:?}"
        );
        let fp = queued(&r, &follower.id).await;
        assert!(
            fp.as_ref().is_some_and(|p| {
                p.0 == 1 && p.1.contains(&leader.id) && (!handover || p.1.contains("outgoing PID"))
            }),
            "follower not attached at rank 1: {fp:?}"
        );
        let op = queued(&r, &other.id).await;
        assert!(
            op.as_ref()
                .is_some_and(|p| p.0 == 2 && (!handover || p.1.contains("outgoing PID"))),
            "other not ranked second: {op:?}"
        );
        let rp = queued(&r, &ready.id).await;
        assert!(
            rp.as_ref()
                .is_some_and(|p| p.0 == 3 && (!handover || p.1.contains("outgoing PID"))),
            "ready gate not ranked third: {rp:?}"
        );
        let w = waiting(&r).await;
        assert!(
            w.as_ref()
                .is_some_and(|w| w.0 == 3 && (!handover || w.1.contains("outgoing PID"))),
            "builder waiting count mismatch: {w:?}"
        );
    };
    let what = "the repeat took a queue place";
    leader_run
        .run(what, |s| expect_queued(s, 1, false).then_some(()))
        .await;
    follower_run
        .run(what, |s| {
            (expect_queued(s, 1, false)
                && s.reason.as_deref().is_some_and(|w| w.contains(&leader.id)))
            .then_some(())
        })
        .await;
    other_run
        .run(what, |s| expect_queued(s, 2, false).then_some(()))
        .await;
    ready_run
        .run(what, |s| expect_queued(s, 3, false).then_some(()))
        .await;
    host.builder(what, |b| {
        b.waiting
            .as_ref()
            .is_some_and(|w| w.jobs == 3)
            .then_some(())
    })
    .await;
    assert_queued_together(false).await;

    let (in_stop, _in_hup, incoming) = r.incoming(&r.cfg, None);
    let _ = r.hup.send(true);
    let what = "the incoming builder did not restore the queue";
    leader_run
        .run(what, |s| expect_queued(s, 1, true).then_some(()))
        .await;
    follower_run
        .run(what, |s| {
            (expect_queued(s, 1, true)
                && s.reason.as_deref().is_some_and(|w| w.contains(&leader.id)))
            .then_some(())
        })
        .await;
    other_run
        .run(what, |s| expect_queued(s, 2, true).then_some(()))
        .await;
    ready_run
        .run(what, |s| expect_queued(s, 3, true).then_some(()))
        .await;
    host.builder(what, |b| {
        b.waiting
            .as_ref()
            .is_some_and(|w| w.jobs == 3 && w.reason.contains("outgoing PID"))
            .then_some(())
    })
    .await;
    assert_queued_together(true).await;
    store::cancel_queued(&r.bus, &ready.id).await.unwrap();
    std::fs::write(&go, "").unwrap();
    for j in [&busy, &leader, &other] {
        let s = r.receipt(&j.id).await;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
        assert_eq!(s.queue_position, None);
    }
    let s = r.receipt(&follower.id).await;
    assert_eq!(s.id, follower.id);
    assert_eq!(s.reused.unwrap().from, leader.id);
    assert_eq!(
        marks(&r).len(),
        5,
        "one long start/end and three quick runs"
    );
    assert_eq!(r.receipt(&ready.id).await.status, BuildStatus::NotRun);
    let _ = in_stop.send(true);
    tokio::time::timeout(Duration::from_secs(60), incoming)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    r.stop().await;
}

/// hgl-ai#1530: jobs sent to a full lane show on the hub as queued, each with its place
/// and why it waits, and the builder record counts them; they start in the order sent,
/// and a started job's record no longer shows a place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_lane_shows_its_queue_and_starts_it_in_order() {
    let Some(r) = Rig::start().await else {
        return;
    };
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let long = step_job(&r, "20261210-080000-aaaaaa", "long");
    r.send(&long).await;
    until("the long build did not start", || async {
        marks(&r).iter().any(|m| m.starts_with("long "))
    })
    .await;
    let ids = [
        "20261210-080001-bbbbbb",
        "20261210-080002-cccccc",
        "20261210-080003-dddddd",
    ];
    for id in ids {
        r.send(&step_job(&r, id, "quick")).await;
    }
    let busy = "1/1 slots busy".to_string();
    until("the waiting jobs are not shown in order", || async {
        let mut places = Vec::new();
        for id in ids {
            places.push(queued(&r, id).await);
        }
        places == [1, 2, 3].map(|n| Some((n, busy.clone())))
    })
    .await;
    until("the builder record does not count them", || async {
        waiting(&r).await == Some((3, busy.clone()))
    })
    .await;
    // What `build status` prints of it.
    let first = store::run_get(&r.bus, ids[0]).await.unwrap().unwrap();
    let text = hgl_ai_build::summary::render(&first);
    assert!(
        text.contains("QUEUED")
            && text.contains("  position 1 in the queue of lab1\n  1/1 slots busy\n"),
        "{text}"
    );
    assert!(
        !marks(&r).iter().any(|m| m.starts_with("quick ")),
        "{:?}",
        marks(&r)
    );

    std::fs::write(r.root.join("go"), "").unwrap();
    for id in std::iter::once(long.id.as_str()).chain(ids) {
        let s = r.receipt(id).await;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
        assert_eq!(s.queue_position, None, "{s:?}");
    }
    let quick: Vec<String> = marks(&r)
        .into_iter()
        .filter(|m| m.starts_with("quick "))
        .collect();
    assert_eq!(
        quick,
        ids.map(|id| format!("quick {id}")),
        "first sent, first run"
    );
    until("the builder record still counts waiting jobs", || async {
        waiting(&r).await.is_none()
    })
    .await;
    r.stop().await;
}

/// hgl-ai#1530, as seen on linux192: during a handover between builders with a step pool,
/// the incoming builder takes a job at once, beside the outgoing builder's build, instead
/// of waiting for that build to end. Its step waits only for the bytes the outgoing build
/// holds (a 1 GiB pool, one 1 GiB step each): it runs after the outgoing step ends. A job
/// sent while every slot is busy shows why it waits, naming the outgoing PID.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pooled_handover_admits_against_the_outgoing_reservations() {
    let Some(mut r) = Rig::start_with(Opts {
        concurrency: Some(2),
        step_memory_gib: Some(1),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    // The outgoing builder, managed: restart the rig's service as one.
    r.halt().await;
    let cfg = r.cfg.clone();
    let (stop, hup, outgoing) = r.incoming(&cfg, None);
    r.stop = stop;
    r.hup = hup;
    r.svc = Some(outgoing);
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    // At the first head: only the incoming job checks out the second.
    let mut long = r.job("20261210-090000-aaaaaa", &r.heads[0]);
    long.steps = Some(vec!["long".into()]);
    r.send(&long).await;
    until("the long build did not start", || async {
        marks(&r).iter().any(|m| m.starts_with("long "))
    })
    .await;

    let (in_stop, _in_hup, incoming) = r.incoming(&cfg, None);
    let _ = r.hup.send(true);
    until("the incoming builder did not take the label", || async {
        r.bus
            .builders()
            .await
            .unwrap()
            .iter()
            .any(|b| b.outgoing.as_ref().is_some_and(|o| o.jobs == 1))
    })
    .await;
    // Taken at once; its step waits for the pool.
    let quick = step_job(&r, "20261210-090001-bbbbbb", "quick");
    r.send(&quick).await;
    until("the incoming builder did not take the job", || async {
        store::run_get(&r.bus, &quick.id)
            .await
            .unwrap()
            .is_some_and(|s| s.status == BuildStatus::Running)
    })
    .await;
    // Checked out, its step ready: it still does not run while the outgoing step holds
    // the pool. Correct code never runs it here; the window only lets a pool that does
    // not count the outgoing bytes show itself.
    let slots = r.root.join("work/builder/cargo-cache").join(mine());
    until("the job was not checked out", || async {
        std::fs::read_dir(&slots).is_ok_and(|d| {
            d.flatten().any(|e| {
                std::fs::read_to_string(e.path().join("src/f.txt")).is_ok_and(|t| t == "two\n")
            })
        })
    })
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !marks(&r).contains(&format!("quick {}", quick.id)),
        "{:?}",
        marks(&r)
    );
    // Both slots busy, one by the outgoing builder: a third job says so.
    let third = step_job(&r, "20261210-090002-cccccc", "quick");
    r.send(&third).await;
    let why = format!("2/2 slots busy, 1 by outgoing PID {}", std::process::id());
    until("the job behind them does not say why it waits", || async {
        queued(&r, &third.id).await == Some((1, why.clone()))
    })
    .await;

    std::fs::write(r.root.join("go"), "").unwrap();
    for id in [&long.id, &quick.id, &third.id] {
        let s = r.receipt(id).await;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
        let launched = s
            .steps
            .iter()
            .find(|step| step.status == hgl_ai_proto::build::StepStatus::Pass)
            .unwrap();
        assert!(launched.start_offset_ms.is_some());
        assert!(launched.admission_wait_ms.is_some());
    }
    let m = marks(&r);
    let at = |line: String| {
        m.iter()
            .position(|l| *l == line)
            .unwrap_or_else(|| panic!("no {line}: {m:?}"))
    };
    assert!(
        at(format!("long-end {}", long.id)) < at(format!("quick {}", quick.id)),
        "the incoming step waited for the outgoing one's bytes: {m:?}"
    );
    let ended = tokio::time::timeout(Duration::from_secs(60), r.svc.take().unwrap())
        .await
        .unwrap();
    assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
    let _ = in_stop.send(true);
    let stopped = tokio::time::timeout(Duration::from_secs(60), incoming)
        .await
        .unwrap();
    assert!(matches!(stopped, Ok(Ok(()))), "{stopped:?}");
}

/// hgl-ai#1530 r23: a former builder process took job A and stopped before it returned
/// it (here the test holds A, unacknowledged, as that process). Jobs sent later to the
/// replacement, with its one slot free, wait for A: they show why and none starts, even
/// once they fill its held queue (3 here) and more wait behind them. When A comes back
/// (its delay over) the full lane still pulls it: A runs first, then the rest in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_a_former_process_took_runs_before_a_later_one() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let a = step_job(&r, "20261210-110000-aaaaaa", "quick");
    r.send(&a).await;
    // The former process: it took A and has not returned it.
    let mut former = r
        .bus
        .inbox(&Seat::new("builder-lab1").unwrap())
        .await
        .unwrap();
    let took = former.fetch(1, Duration::from_secs(30)).await.unwrap();
    assert_eq!(took.len(), 1);
    assert!(took[0].note.body.contains(&a.id), "{:?}", took[0].note);

    let lanes = service::lanes(&r.cfg, PathBuf::from("ssh")).unwrap();
    lanes[0].set_held_max(3);
    let lane = lanes[0].clone();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let next = tokio::spawn(service::serve(r.bus.clone(), lanes, r.settings.clone(), rx));
    let later: Vec<BuildJob> = ["bbbbbb", "cccccc", "dddddd", "eeeeee"]
        .iter()
        .map(|s| step_job(&r, &format!("20261210-110001-{s}"), "quick"))
        .collect();
    for j in &later {
        r.send(j).await;
    }
    let why = "waiting for 1 earlier jobs a former builder process took to come back";
    until("the held queue does not wait for A", || async {
        let mut places = Vec::new();
        for j in &later[..3] {
            places.push(queued(&r, &j.id).await);
        }
        places == [1, 2, 3].map(|n| Some((n, why.to_string())))
    })
    .await;
    // The builder record is the heartbeat's, written apart from the run records: a
    // heartbeat still probing tools has not written the count yet (hgl-ai#1708).
    until(
        "the builder record does not count the held jobs",
        || async { waiting(&r).await == Some((3, why.to_string())) },
    )
    .await;
    // While A stays away, the pulls for it take E and hand it back: the queue holds 3,
    // never more.
    until("E was not pulled and handed back", || async {
        lane.queue_high_water() == (3, 1)
    })
    .await;
    // E is not counted as an older job elsewhere (r23 7724). The window only gives the
    // passes after its return time to show that it is.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(waiting(&r).await, Some((3, why.to_string())));
    assert_eq!(store::run_get(&r.bus, &later[3].id).await.unwrap(), None);
    assert_eq!(queued(&r, &later[0].id).await, Some((1, why.to_string())));
    assert!(marks(&r).is_empty(), "{:?}", marks(&r));

    // A comes back: the full lane pulls it, and it starts first.
    took[0].nak(Duration::ZERO).await.unwrap();
    let order: Vec<&BuildJob> = std::iter::once(&a).chain(&later).collect();
    for j in &order {
        let s = r.receipt(&j.id).await;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    }
    assert_eq!(
        marks(&r),
        order
            .iter()
            .map(|j| format!("quick {}", j.id))
            .collect::<Vec<_>>(),
        "first sent, first run, and the queue drains"
    );
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(60), next)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// A request sent immediately after drain sees the gate before the lane's next
/// heartbeat. Its detached sender can already read the job's place on the hub.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drain_records_new_builds_and_starts_them_on_resume() {
    let Some(r) = Rig::start().await else { return };
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    until("the builder did not register", || async {
        r.bus.builders().await.unwrap().iter().any(|b| b.ready())
    })
    .await;
    let gate = service::gate_key("lab1");
    r.bus.state_put(&gate, "drain").await.unwrap();
    let j = step_job(&r, "20261212-120001-aaaaaa", "quick");
    let builders = r.bus.builders().await.unwrap();
    let b = hgl_ai_build::request::choose(&builders, r.lane.exec.platform(), None, None).unwrap();
    assert_eq!(b.state, "draining");
    hgl_ai_build::request::send(&r.bus, Seat::new("w1").unwrap(), &b, &j)
        .await
        .unwrap();
    until("the drain did not record the job", || async {
        queued(&r, &j.id).await == Some((1, "the builder is draining".into()))
    })
    .await;
    assert!(marks(&r).is_empty());
    r.bus.state_del(&gate).await.unwrap();
    assert_eq!(r.receipt(&j.id).await.status, BuildStatus::Pass);
    assert_eq!(marks(&r), [format!("quick {}", j.id)]);
    r.stop().await;
}

/// The live gate can close even after the last read before the Running CAS.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drain_during_the_running_claim_keeps_the_job_queued() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    until("the builder did not register", || async {
        r.bus.builders().await.unwrap().iter().any(|b| b.ready())
    })
    .await;
    let j = step_job(&r, "20261212-120002-bbbbbb", "quick");
    let mut moved = hgl_ai_build::request::queued(&j, &r.lane.record());
    moved.reoffered_from = Some("other".into());
    store::run_put(&r.bus, &moved).await.unwrap();
    let pause = r
        .bus
        .pause_write_fixture(&hgl_ai_proto::build::run_key(&j.id), 0);
    r.send(&j).await;
    tokio::time::timeout(Duration::from_secs(60), pause.wait())
        .await
        .unwrap();
    let gate = service::gate_key("lab1");
    r.bus.state_put(&gate, "drain").await.unwrap();
    let marker = r.lane.logs.join(&j.id).join("requeued");
    assert!(
        marker.is_file(),
        "a claim must be recoverable before it can land"
    );
    let rollback = r
        .bus
        .pause_write_fixture(&hgl_ai_proto::build::run_key(&j.id), 0);
    pause.wait().await;
    tokio::time::timeout(Duration::from_secs(60), rollback.wait())
        .await
        .unwrap();
    let provisional = store::run_get(&r.bus, &j.id).await.unwrap().unwrap();
    assert_eq!(provisional.status, BuildStatus::Running);
    assert_eq!(provisional.reoffered_from, moved.reoffered_from);
    assert!(marker.is_file());
    rollback.wait().await;
    until("the claim did not return to the drained queue", || async {
        queued(&r, &j.id).await == Some((1, "the builder is draining".into()))
    })
    .await;
    assert_eq!(
        store::run_get(&r.bus, &j.id)
            .await
            .unwrap()
            .unwrap()
            .reoffered_from,
        moved.reoffered_from
    );
    assert!(marks(&r).is_empty());

    // Restart with the hub record captured before rollback and the real
    // on-disk marker. The stopped lane returns the same pending delivery.
    r.halt().await;
    store::run_put(&r.bus, &provisional).await.unwrap();
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    until("the restarted lane did not hold the job", || async {
        queued(&r, &j.id).await == Some((1, "the builder is draining".into()))
    })
    .await;
    assert!(marks(&r).is_empty());
    r.bus.state_del(&gate).await.unwrap();
    let result = r.receipt(&j.id).await;
    assert_eq!(result.status, BuildStatus::Pass);
    assert_eq!(result.reoffered_from, moved.reoffered_from);
    assert_eq!(marks(&r), [format!("quick {}", j.id)]);
    assert!(!marker.exists());
    r.stop().await;
}

/// hgl-ai#1530 r23, on a handover (two slots, no pool). The outgoing builder runs X1 and
/// X2 and holds A, sent after them. Retirement returns A, which a former process then
/// takes. The incoming builder holds B, sent later. B waits for A when X1 ends and is
/// acknowledged (its run marker goes before its ack) and frees a slot, and after X2 ends
/// and the outgoing builder exits. When A comes back, it gets the first slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_handover_keeps_a_later_job_behind_an_older_one_held_elsewhere() {
    let Some(mut r) = Rig::start_with(Opts {
        concurrency: Some(2),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    r.halt().await;
    let cfg = r.cfg.clone();
    let (stop, hup, outgoing) = r.incoming(&cfg, None);
    r.stop = stop;
    r.hup = hup;
    r.svc = Some(outgoing);
    let recipe = format!(
        "repo = \"demo\"\n\
         [[step]]\nname = \"long\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"long $HGL_AI_BUILD_ID\\\" >> {m} && while [ ! -e {g} ]; do sleep 0.1; done\"\n\
         [[step]]\nname = \"long2\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"long2 $HGL_AI_BUILD_ID\\\" >> {m} && while [ ! -e {g}2 ]; do sleep 0.1; done\"\n\
         [[step]]\nname = \"quick\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         run = \"echo \\\"quick $HGL_AI_BUILD_ID\\\" >> {m} && test -f f.txt\"\n",
        m = r.root.join("marks").display(),
        g = r.root.join("go").display(),
    );
    store::recipe_put(&r.bus, &recipe, None).await.unwrap();
    let mut x1 = r.job("20261210-120000-aaaaaa", &r.heads[0]);
    x1.steps = Some(vec!["long".into()]);
    let mut x2 = r.job("20261210-120000-bbbbbb", &r.heads[1]);
    x2.steps = Some(vec!["long2".into()]);
    r.send(&x1).await;
    r.send(&x2).await;
    until("X1 and X2 did not start", || async {
        let m = marks(&r);
        m.iter().any(|l| l.starts_with("long ")) && m.iter().any(|l| l.starts_with("long2 "))
    })
    .await;
    let a = step_job(&r, "20261210-120001-cccccc", "quick");
    r.send(&a).await;
    until("the outgoing builder does not hold A", || async {
        waiting(&r).await.is_some_and(|(jobs, _)| jobs == 1)
    })
    .await;

    // Retired, the outgoing builder returns A (its own record stops counting it), and a
    // former process takes it.
    let gate = service::gate_key("lab1");
    r.bus.state_put(&gate, "retire").await.unwrap();
    until("the outgoing builder did not return A", || async {
        waiting(&r).await.is_none()
    })
    .await;
    let mut former = r
        .bus
        .inbox(&Seat::new("builder-lab1").unwrap())
        .await
        .unwrap();
    let took = former.fetch(1, Duration::from_secs(30)).await.unwrap();
    assert_eq!(took.len(), 1);
    assert!(took[0].note.body.contains(&a.id), "{:?}", took[0].note);
    r.bus.state_del(&gate).await.unwrap();

    r.settings.wait_for_outgoing = true;
    let (lane, in_stop, incoming) = lane_holding(&r, 2);
    let _ = r.hup.send(true);
    until("the incoming builder did not take the label", || async {
        r.bus
            .builders()
            .await
            .unwrap()
            .iter()
            .any(|b| b.outgoing.as_ref().is_some_and(|o| o.jobs == 2))
    })
    .await;
    let b = step_job(&r, "20261210-120002-dddddd", "quick");
    r.send(&b).await;
    until("B does not wait for the slots", || async {
        queued(&r, &b.id)
            .await
            .is_some_and(|(n, why)| n == 1 && why.starts_with("2/2 slots busy"))
    })
    .await;

    // X1 ends and is acknowledged: a slot frees, and B waits for A instead.
    std::fs::write(r.root.join("go"), "").unwrap();
    let s = r.receipt(&x1.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let why = "waiting for 1 earlier jobs a former builder process took to come back";
    until("B does not wait for A", || async {
        queued(&r, &b.id).await == Some((1, why.to_string()))
    })
    .await;
    // X2 ends; the outgoing builder exits. B still waits. X2's run is released before its
    // ack reaches the hub, so a pass in between still counts X2 as outstanding and shows one
    // job too many (hgl-ai#1821). B does not start in that pass, and the next one corrects
    // the record: wait for it rather than sample the window.
    std::fs::write(r.root.join("go2"), "").unwrap();
    let s = r.receipt(&x2.id).await;
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    let ended = tokio::time::timeout(Duration::from_secs(60), r.svc.take().unwrap())
        .await
        .unwrap();
    assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
    until("B does not wait for A after X2 ends", || async {
        queued(&r, &b.id).await == Some((1, why.to_string()))
    })
    .await;
    assert_eq!(lane.first_dispatch.get(), None);
    assert!(
        !marks(&r).iter().any(|m| m.starts_with("quick ")),
        "{:?}",
        marks(&r)
    );

    took[0].nak(Duration::ZERO).await.unwrap();
    for id in [&a.id, &b.id] {
        let s = r.receipt(id).await;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    }
    // Both slots are free. The lane must dispatch A first, but independent
    // checkouts and input verification can put either shell at the marks file first.
    assert_eq!(lane.first_dispatch.get(), Some(&a.id));
    let mut quick: Vec<String> = marks(&r)
        .into_iter()
        .filter(|m| m.starts_with("quick "))
        .collect();
    quick.sort();
    assert_eq!(
        quick,
        [format!("quick {}", a.id), format!("quick {}", b.id)]
    );
    let _ = in_stop.send(true);
    let stopped = tokio::time::timeout(Duration::from_secs(60), incoming)
        .await
        .unwrap();
    assert!(matches!(stopped, Ok(Ok(()))), "{stopped:?}");
}

/// A builder service of the rig's configuration holding at most `held` jobs.
fn lane_holding(
    r: &Rig,
    held: usize,
) -> (
    Arc<service::Lane>,
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<Result<(), service::ServiceError>>,
) {
    let lanes = service::lanes(&r.cfg, PathBuf::from("ssh")).unwrap();
    lanes[0].set_held_max(held);
    let lane = lanes[0].clone();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let svc = tokio::spawn(service::serve(r.bus.clone(), lanes, r.settings.clone(), rx));
    (lane, tx, svc)
}

/// The former process: the builder inbox's next delivery, taken and kept unacknowledged.
async fn take_as_former(r: &Rig, id: &str) -> hgl_ai_bus::Delivery {
    let mut former = r
        .bus
        .inbox(&Seat::new("builder-lab1").unwrap())
        .await
        .unwrap();
    let mut took = former.fetch(1, Duration::from_secs(30)).await.unwrap();
    assert_eq!(took.len(), 1);
    assert!(took[0].note.body.contains(id), "{:?}", took[0].note);
    took.remove(0)
}

/// A former reader withholds A. B and X are both redelivered, but X still
/// runs in the outgoing process. B must wait in the free slot, even after
/// the original X delivery acknowledges the redelivery out of order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_redelivered_outgoing_run_and_its_late_ack_never_hide_an_older_retry() {
    let Some(mut r) = Rig::start_with(Opts {
        concurrency: Some(2),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let a = step_job(&r, "20261212-100001-aaaaaa", "quick");
    let b = step_job(&r, "20261212-100002-bbbbbb", "quick");
    let x = step_job(&r, "20261212-100003-cccccc", "quick");
    for j in [&a, &b, &x] {
        r.send(j).await;
    }
    let da = take_as_former(&r, &a.id).await;
    let db = take_as_former(&r, &b.id).await;
    let dx = take_as_former(&r, &x.id).await;
    let marker = r.lane.runs.register(&x.id, dx.seq).unwrap();
    db.nak(Duration::ZERO).await.unwrap();
    dx.nak(Duration::ZERO).await.unwrap();
    let (lane, tx, svc) = lane_holding(&r, 4);
    let client = async_nats::ConnectOptions::with_token(r._nats.token().to_string())
        .connect(r._nats.url())
        .await
        .unwrap();
    let stream = async_nats::jetstream::new(client)
        .get_stream("HGL_NOTES")
        .await
        .unwrap();
    until("the hub did not redeliver B and X", || async {
        stream
            .consumer_info(lane.inbox.consumer())
            .await
            .unwrap()
            .num_redelivered
            >= 2
    })
    .await;
    // The next pull proves the lane has processed both redeliveries.
    let c = step_job(&r, "20261212-100004-dddddd", "quick");
    r.send(&c).await;
    let why = "waiting for 1 earlier jobs a former builder process took to come back";
    until("C did not queue behind B", || async {
        queued(&r, &c.id).await == Some((2, why.into()))
    })
    .await;
    assert_eq!(lane.outgoing().unwrap().1, 1);
    assert_eq!(queued(&r, &b.id).await, Some((1, why.into())));
    assert!(marks(&r).is_empty());

    drop(marker);
    dx.ack().await.unwrap();
    let d = step_job(&r, "20261212-100005-eeeeee", "quick");
    r.send(&d).await;
    until("B passed A after the late ACK", || async {
        queued(&r, &d.id).await == Some((3, why.into()))
    })
    .await;
    assert_eq!(r.inbox_counts().await.0, 4);
    assert!(marks(&r).is_empty());
    da.nak(Duration::ZERO).await.unwrap();
    let order = [&a, &b, &c, &d];
    for j in order {
        assert_eq!(r.receipt(&j.id).await.status, BuildStatus::Pass);
    }
    let mut seen = marks(&r);
    seen.sort();
    assert_eq!(seen, order.map(|j| format!("quick {}", j.id)));
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// A redelivery that arrives after release can finish publication even
/// with the queue full and A outstanding. It cannot execute a step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_final_redelivery_can_settle_while_a_younger_build_waits() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let a = step_job(&r, "20261212-110001-aaaaaa", "quick");
    let b = step_job(&r, "20261212-110002-bbbbbb", "quick");
    let x = step_job(&r, "20261212-110003-cccccc", "quick");
    for j in [&a, &b, &x] {
        r.send(j).await;
    }
    let da = take_as_former(&r, &a.id).await;
    let db = take_as_former(&r, &b.id).await;
    let dx = take_as_former(&r, &x.id).await;
    let summary = hgl_ai_build::request::queued(&x, &r.lane.record());
    store::run_put(&r.bus, &summary).await.unwrap();
    store::cancel_queued(&r.bus, &x.id).await.unwrap();
    db.nak(Duration::ZERO).await.unwrap();
    let (lane, tx, svc) = lane_holding(&r, 1);
    until("B was not held", || async {
        queued(&r, &b.id).await.is_some()
    })
    .await;
    dx.nak(Duration::ZERO).await.unwrap();
    assert_eq!(
        r.receipt(&x.id).await.reason.as_deref(),
        Some(store::CANCELLED)
    );
    assert!(marks(&r).is_empty());
    assert_eq!(lane.queue_high_water().0, 1);
    da.nak(Duration::ZERO).await.unwrap();
    for j in [&a, &b] {
        assert_eq!(r.receipt(&j.id).await.status, BuildStatus::Pass);
    }
    assert_eq!(
        marks(&r),
        [format!("quick {}", a.id), format!("quick {}", b.id)]
    );
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// X still owes a notification after restart, Y has only its receipt. Neither
/// redelivery gets a place or covers for A after Y's original ACK lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trimmed_replays_take_neither_queue_positions_nor_pending_credit() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let a = step_job(&r, "20261212-130001-aaaaaa", "quick");
    let mut x = step_job(&r, "20261212-130002-bbbbbb", "quick");
    x.notify = Some(Seat::new("w5").unwrap());
    let y = step_job(&r, "20261212-130003-cccccc", "quick");
    let b = step_job(&r, "20261212-130004-dddddd", "quick");
    for j in [&a, &x, &y, &b] {
        r.send(j).await;
    }
    let da = take_as_former(&r, &a.id).await;
    let dx = take_as_former(&r, &x.id).await;
    let dy = take_as_former(&r, &y.id).await;
    let mut saved = hgl_ai_build::request::queued(&x, &r.lane.record());
    saved.status = BuildStatus::Pass;
    store::run_put(&r.bus, &saved).await.unwrap();
    store::publish_receipt(
        &r.bus,
        &r.lane.inbox,
        &x.reply_to,
        &saved,
        x.issue,
        Some(store::ReceiptGeneration::Delivery(dx.seq)),
    )
    .await
    .unwrap();
    let dir = r.lane.logs.join(&x.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("request.json"), serde_json::to_vec(&x).unwrap()).unwrap();
    std::fs::write(dir.join("publishing"), b"").unwrap();
    let mut result = serde_json::to_value(&saved).unwrap();
    result["delivery"] = dx.seq.into();
    std::fs::write(
        dir.join(store::SUMMARY_FILE),
        serde_json::to_vec(&result).unwrap(),
    )
    .unwrap();
    let mut published = hgl_ai_build::request::queued(&y, &r.lane.record());
    published.status = BuildStatus::Pass;
    store::run_put(&r.bus, &published).await.unwrap();
    store::publish_receipt(
        &r.bus,
        &r.lane.inbox,
        &y.reply_to,
        &published,
        y.issue,
        Some(store::ReceiptGeneration::Delivery(dy.seq)),
    )
    .await
    .unwrap();
    assert_eq!(store::trim(&r.bus, 0).await.unwrap(), 2);
    service::prune_logs(&r.lane.logs, 0);

    let gate = service::gate_key("lab1");
    r.bus.state_put(&gate, "drain").await.unwrap();
    dx.nak(Duration::ZERO).await.unwrap();
    dy.nak(Duration::ZERO).await.unwrap();
    let (lane, tx, svc) = lane_holding(&r, 4);
    until(
        "the drained lane did not hold both replays and B",
        || async { lane.queue_high_water().0 == 3 && queued(&r, &b.id).await.is_some() },
    )
    .await;
    assert_eq!(
        queued(&r, &b.id).await,
        Some((1, "the builder is draining".into()))
    );
    assert_eq!(lane.record().waiting.unwrap().jobs, 1);
    for j in [&x, &y] {
        assert!(store::run_get(&r.bus, &j.id).await.unwrap().is_none());
    }
    // Only Y completed publication before the restart. X needs redelivery.
    dy.ack().await.unwrap();
    r.bus.state_del(&gate).await.unwrap();
    until(
        "the saved result did not reach the requesting turn",
        || async { r.last_seq("w5").await.is_some() },
    )
    .await;
    assert_eq!(r.receipt(&x.id).await.status, BuildStatus::Pass);
    let why = "waiting for 1 earlier jobs a former builder process took to come back";
    until("B did not wait for A after the late ACK", || async {
        queued(&r, &b.id).await == Some((1, why.into()))
    })
    .await;
    assert!(
        !lane.logs.join(&y.id).exists(),
        "receipt replay recreated logs"
    );
    assert!(marks(&r).is_empty());
    da.nak(Duration::ZERO).await.unwrap();
    for j in [&a, &b] {
        assert_eq!(r.receipt(&j.id).await.status, BuildStatus::Pass);
    }
    assert_eq!(
        marks(&r),
        [format!("quick {}", a.id), format!("quick {}", b.id)]
    );
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// hgl-ai#1530 r23 (Forge 7742, architect 58119), one slot and a held limit of one: a
/// former process withholds A; B is held; A comes back and displaces B, which is handed
/// back; C is sent while A runs and B is away. A newer C never passes the returned B:
/// the jobs start A, B, C, each once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_handed_back_at_the_limit_keeps_its_place() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let mut a = r.job("20261210-160000-aaaaaa", &r.heads[0]);
    a.steps = Some(vec!["long".into()]);
    r.send(&a).await;
    let took = take_as_former(&r, &a.id).await;
    let (_lane, tx, svc) = lane_holding(&r, 1);
    let b = step_job(&r, "20261210-160001-bbbbbb", "quick");
    r.send(&b).await;
    let why = "waiting for 1 earlier jobs a former builder process took to come back";
    until("B does not wait for A", || async {
        queued(&r, &b.id).await == Some((1, why.to_string()))
    })
    .await;

    took.nak(Duration::ZERO).await.unwrap();
    // C goes out as soon as A runs, within the second B is handed back for.
    until("A did not start", || async {
        store::run_get(&r.bus, &a.id)
            .await
            .unwrap()
            .is_some_and(|s| s.status == BuildStatus::Running)
    })
    .await;
    let c = step_job(&r, "20261210-160002-cccccc", "quick");
    r.send(&c).await;
    std::fs::write(r.root.join("go"), "").unwrap();
    for id in [&a.id, &b.id, &c.id] {
        let s = r.receipt(id).await;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    }
    assert_eq!(
        marks(&r)
            .into_iter()
            .filter(|m| !m.starts_with("long-end "))
            .collect::<Vec<_>>(),
        [
            format!("long {}", a.id),
            format!("quick {}", b.id),
            format!("quick {}", c.id)
        ],
        "A, B, C, each once"
    );
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// hgl-ai#1530 r23 (Forge 7742, architect 58119): the bound. With a held limit H = 3 and
/// one slot, the inbox hands out at most H + 1 + RECOVERY_ALLOWANCE = 8 jobs
/// unacknowledged, however long the backlog. A former process withholds A; 12 later jobs
/// are sent. At capacity the hub counts 8 handed out and 5 not handed out, the lane has
/// held at most 3 and handed back at most 8, and nothing has started. When A comes back
/// at the cap, A runs first and the whole backlog drains in the order sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_stays_within_the_bound_and_the_backlog_drains_in_order() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let a = step_job(&r, "20261210-170000-aaaaaa", "quick");
    r.send(&a).await;
    let took = take_as_former(&r, &a.id).await;
    let (lane, tx, svc) = lane_holding(&r, 3);
    let cap = 3 + 1 + service::RECOVERY_ALLOWANCE;
    let later: Vec<BuildJob> = (1..=12)
        .map(|n| step_job(&r, &format!("20261210-170000-{n:06x}"), "quick"))
        .collect();
    for j in &later {
        r.send(j).await;
    }
    until("recovery did not reach the cap", || async {
        let (handed_out, _, max) = r.inbox_counts().await;
        handed_out == cap as u64 && max == cap as i64 && waiting(&r).await.is_some()
    })
    .await;
    // Several recovery passes at the cap.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (handed_out, undelivered, _) = r.inbox_counts().await;
    assert_eq!(
        (handed_out, undelivered),
        (cap as u64, 13 - cap as u64),
        "the excess stays in the inbox"
    );
    let (held, returned) = lane.queue_high_water();
    assert!(
        held <= 3 && returned <= cap,
        "high water {held} held, {returned} handed back"
    );
    assert!(waiting(&r).await.is_some_and(|(jobs, _)| jobs <= 3));
    assert!(marks(&r).is_empty(), "{:?}", marks(&r));

    took.nak(Duration::ZERO).await.unwrap();
    let order: Vec<&BuildJob> = std::iter::once(&a).chain(&later).collect();
    for j in &order {
        let s = r.receipt(&j.id).await;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    }
    assert_eq!(
        marks(&r),
        order
            .iter()
            .map(|j| format!("quick {}", j.id))
            .collect::<Vec<_>>(),
        "the backlog drains in the order sent"
    );
    let (held, returned) = lane.queue_high_water();
    assert!(
        held <= 3 && returned <= cap,
        "high water {held} held, {returned} handed back"
    );
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// hgl-ai#1530 r23 (Forge 7770): a job handed back at the held limit that ages out of the
/// notes stream while away holds nothing up. One slot, a held limit of one: a former
/// process withholds A; B is held; A comes back and displaces B, handed back (here for
/// longer than the test). While A runs, B ages out (the stream's `max_age`, made short for
/// the moment); JetStream never hands it out again. C, sent then, starts once A ends, with
/// the lane up all along.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_handed_back_job_that_ages_out_holds_nothing_up() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let mut a = r.job("20261210-180000-aaaaaa", &r.heads[0]);
    a.steps = Some(vec!["long".into()]);
    r.send(&a).await;
    let took = take_as_former(&r, &a.id).await;
    let (lane, tx, svc) = lane_holding(&r, 1);
    lane.set_return_delay(Duration::from_secs(3600));
    let b = step_job(&r, "20261210-180001-bbbbbb", "quick");
    r.send(&b).await;
    let why = "waiting for 1 earlier jobs a former builder process took to come back";
    until("B does not wait for A", || async {
        queued(&r, &b.id).await == Some((1, why.to_string()))
    })
    .await;
    took.nak(Duration::ZERO).await.unwrap();
    until("A did not start", || async {
        store::run_get(&r.bus, &a.id)
            .await
            .unwrap()
            .is_some_and(|s| s.status == BuildStatus::Running)
    })
    .await;
    assert_eq!(lane.queue_high_water(), (1, 1), "B was handed back");

    r.age_out_notes().await;
    let c = step_job(&r, "20261210-180002-cccccc", "quick");
    r.send(&c).await;
    std::fs::write(r.root.join("go"), "").unwrap();
    for id in [&a.id, &c.id] {
        let s = r.receipt(id).await;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    }
    assert_eq!(
        marks(&r)
            .into_iter()
            .filter(|m| !m.starts_with("long-end "))
            .collect::<Vec<_>>(),
        [format!("long {}", a.id), format!("quick {}", c.id)],
        "B aged out and never ran; C did not wait for it"
    );
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// hgl-ai#1530 r23 (Forge 7770): a lane opening on a durable already past its new cap.
/// One slot and a held limit of one make the cap 6. A former process took A and eight
/// later jobs under the former cap; it withholds A and returns the eight at once, so nine
/// are handed out. While A stays away the hub hands out nothing new (a tenth job stays in
/// the inbox), the lane holds one and remembers fewer than the nine it inherited, and
/// nothing starts. When A comes back it starts first and all ten drain in the order sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lane_opening_above_its_cap_recovers_the_oldest_and_drains_in_order() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let a = step_job(&r, "20261210-190000-aaaaaa", "quick");
    let later: Vec<BuildJob> = (1..=8)
        .map(|n| step_job(&r, &format!("20261210-190000-{n:06x}"), "quick"))
        .collect();
    for j in std::iter::once(&a).chain(&later) {
        r.send(j).await;
    }
    let mut former = r
        .bus
        .inbox(&Seat::new("builder-lab1").unwrap())
        .await
        .unwrap();
    let mut took = Vec::new();
    while took.len() < 9 {
        let more = former
            .fetch(9 - took.len(), Duration::from_secs(30))
            .await
            .unwrap();
        took.extend(more);
    }
    assert!(took[0].note.body.contains(&a.id), "{:?}", took[0].note);
    let withheld = took.remove(0);
    for d in took {
        d.nak(Duration::ZERO).await.unwrap();
    }
    assert_eq!(r.inbox_counts().await.0, 9);

    let (lane, tx, svc) = lane_holding(&r, 1);
    let cap = 1 + 1 + service::RECOVERY_ALLOWANCE;
    let tenth = step_job(&r, "20261210-190000-00000a", "quick");
    r.send(&tenth).await;
    let why = "waiting for 1 earlier jobs a former builder process took to come back";
    until("the lane does not wait for A", || async {
        let (handed_out, _, max) = r.inbox_counts().await;
        handed_out == 9 && max == cap as i64 && waiting(&r).await == Some((1, why.to_string()))
    })
    .await;
    // Recovery passes above the cap, each half second.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        r.inbox_counts().await,
        (9, 1, cap as i64),
        "nothing new is handed out above the cap"
    );
    let (held, returned) = lane.queue_high_water();
    assert!(
        held <= 1 && returned < 9,
        "high water {held} held, {returned} handed back"
    );
    assert!(marks(&r).is_empty(), "{:?}", marks(&r));

    withheld.nak(Duration::ZERO).await.unwrap();
    let order: Vec<&BuildJob> = std::iter::once(&a)
        .chain(&later)
        .chain(std::iter::once(&tenth))
        .collect();
    for j in &order {
        let s = r.receipt(&j.id).await;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    }
    assert_eq!(
        marks(&r),
        order
            .iter()
            .map(|j| format!("quick {}", j.id))
            .collect::<Vec<_>>(),
        "the oldest first, then the order sent"
    );
    let (held, returned) = lane.queue_high_water();
    assert!(
        held <= 1 && returned < 9,
        "high water {held} held, {returned} handed back"
    );
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// hgl-ai#1530 r23 (Forge 7789): a run outlives its delivery. Two slots, a held limit of
/// one. In stream order: X, which the outgoing process runs (its run file held, its
/// delivery with it); A, which a former reader holds; B, held here; C, handed back at the
/// limit. The hub counts four and the lane accounts for three, so B waits for A with a
/// slot free. X's note then ages out of the stream while X still runs: the hub counts
/// three. X's run is no longer credited, so B still waits; once A comes back, A, B and C
/// run in that order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_whose_delivery_aged_out_hides_no_older_job() {
    let Some(mut r) = Rig::start_with(Opts {
        concurrency: Some(2),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let x = step_job(&r, "20261210-200000-aaaaaa", "quick");
    let a = step_job(&r, "20261210-200001-bbbbbb", "quick");
    r.send(&x).await;
    r.send(&a).await;
    let mut former = r
        .bus
        .inbox(&Seat::new("builder-lab1").unwrap())
        .await
        .unwrap();
    let mut took = Vec::new();
    while took.len() < 2 {
        let more = former
            .fetch(2 - took.len(), Duration::from_secs(30))
            .await
            .unwrap();
        took.extend(more);
    }
    let (dx, da) = (took.remove(0), took.remove(0));
    assert!(dx.note.body.contains(&x.id) && da.note.body.contains(&a.id));

    // The outgoing process runs X (its run file, with X's delivery) before this one starts.
    let logs = service::lanes(&r.cfg, PathBuf::from("ssh")).unwrap()[0]
        .logs
        .clone();
    let outgoing = hgl_ai_build::live::Live::new(&logs);
    let run_x = outgoing.register(&x.id, dx.seq).unwrap();
    let (lane, tx, svc) = lane_holding(&r, 1);
    let mut passes = lane.admission_passes();
    let b = step_job(&r, "20261210-200002-cccccc", "quick");
    let c = step_job(&r, "20261210-200003-dddddd", "quick");
    r.send(&b).await;
    r.send(&c).await;
    let why = "waiting for 1 earlier jobs a former builder process took to come back";
    until("B does not wait for A, with C handed back", || async {
        let (handed_out, _, _) = r.inbox_counts().await;
        handed_out == 4
            && lane.queue_high_water().1 >= 1
            && queued(&r, &b.id).await == Some((1, why.to_string()))
    })
    .await;
    assert_eq!(
        lane.outgoing().map(|(_, jobs)| jobs),
        Some(1),
        "a slot free"
    );

    r.age_out_notes_below(dx.seq + 1).await;
    until("the hub still counts X", || async {
        r.inbox_counts().await.0 == 3
    })
    .await;
    // Two admission passes after X leaves the hub's count: the first may have read
    // `ack_pending` before the purge and written "2 earlier jobs"; the second reads
    // both `ack_pending` and `first_kept` after X aged out, with X's run still held.
    let after_age_out = *passes.borrow_and_update();
    watchdog(
        "admission did not run after X aged out",
        passes.wait_for(|&n| n >= after_age_out + 2),
    )
    .await
    .unwrap();
    let mut run_b = r.watch_run_current(&b.id).await;
    let current = store::run_get(&r.bus, &b.id).await.unwrap().unwrap();
    assert_eq!(
        current.status,
        BuildStatus::Queued,
        "B left the queue before A returned: {current:?}"
    );
    if current.queue_position != Some(1) || current.reason.as_deref() != Some(why) {
        run_b
            .run(
                "B did not settle back to waiting for 1 earlier job after X aged out",
                |s| {
                    assert_eq!(
                        s.status,
                        BuildStatus::Queued,
                        "B left the queue before A returned: {s:?}"
                    );
                    (s.queue_position == Some(1) && s.reason.as_deref() == Some(why)).then_some(())
                },
            )
            .await;
    }
    assert_eq!(queued(&r, &b.id).await, Some((1, why.to_string())));
    assert!(marks(&r).is_empty(), "B started before A: {:?}", marks(&r));

    da.nak(Duration::ZERO).await.unwrap();
    drop(run_x);
    for j in [&a, &b, &c] {
        let s = r.receipt(&j.id).await;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    }
    assert_eq!(
        marks(&r),
        [&a, &b, &c]
            .iter()
            .map(|j| format!("quick {}", j.id))
            .collect::<Vec<_>>(),
        "A, B, C"
    );
    drop(dx);
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_builder_job_writes_completion_evidence_and_run_provenance() {
    use hgl_ai_proto::build::{
        BuildCompletion, RunRecord, completion_delivery_key, completion_digest, run_key,
    };

    let Some(r) = Rig::start().await else {
        return;
    };
    let recipe = "repo='demo'\n[[step]]\nname='ok'\nrun='true'\n";
    store::recipe_put(&r.bus, recipe, None).await.unwrap();
    let mut job = r.job(&hgl_ai_proto::build::new_build_id(), &r.heads[0]);
    job.base = Some(r.heads[0].clone());
    job.issue = 2140;
    job.verdict = None;
    let note =
        hgl_ai_build::request::note(Seat::new("w1").unwrap(), &r.lane.record(), &job).unwrap();
    r.bus.send(&note).await.unwrap();
    let receipt = r.receipt(&job.id).await;
    assert_eq!(receipt.status, BuildStatus::Pass, "{receipt:?}");

    let run_entry = r.bus.build_get(&run_key(&job.id)).await.unwrap().unwrap();
    let record: RunRecord = serde_json::from_slice(&run_entry.value).unwrap();
    assert_eq!(record.handoff, None);
    let proof = record
        .completion
        .expect("builder writes completion provenance on terminal run");
    assert!(
        proof.completion_rev > 0 && proof.completion_rev < run_entry.revision,
        "completion_rev {} must precede run revision {}",
        proof.completion_rev,
        run_entry.revision
    );

    let comp_entry = r
        .bus
        .build_get_revision(
            &completion_delivery_key(proof.delivery),
            proof.completion_rev,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(completion_digest(&comp_entry.value), proof.digest);
    let completion: BuildCompletion = serde_json::from_slice(&comp_entry.value).unwrap();
    completion.check().unwrap();
    assert_eq!(completion.job, job);
    assert_eq!(completion.summary, record.summary);
    r.stop().await;
}
