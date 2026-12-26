//! The seat loop against the fake bus, a local bare "remote", and fake agent CLIs
//! (shell scripts that print fixture output).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
#[cfg(feature = "integration-tests")]
use std::sync::atomic::Ordering;
use std::time::Duration;

use hgl_ai_config::{Binding, Config, SeatConfig, TierModels};
use hgl_ai_proto::{Family, Kind, Note, Role, Runtime, Seat, Tier};
#[cfg(feature = "integration-tests")]
use hgl_ai_proto::{TaskClass, TaskKey};
use hgl_ai_tree::testing::git;
#[cfg(feature = "integration-tests")]
use hgl_ai_tree::testing::{commit, remote};
use hgl_ai_tree::{Git, Layout, Trees};
use tokio::sync::watch;

use crate::fake::{Ev, FakeBus, FixedDisk};
#[cfg(feature = "integration-tests")]
use hgl_ai_bridge::lock::FileLock;
use hgl_ai_bridge::{Bridge, CapMethod, Options, RunState};

use crate::{Deps, Service};

#[cfg(feature = "integration-tests")]
const THREAD: &str = "00000000-0000-4000-8000-000000000002";

const SEAT_FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../seats/fixtures");

fn fixture(name: &str) -> String {
    format!("{SEAT_FIXTURES}/{name}")
}

fn seat(s: &str) -> Seat {
    Seat::new(s).unwrap()
}

/// Replace only agent execution. The real turn still resolves the binding, builds
/// argv and commits the task file, bus record and delivery outcome.
pub(crate) type Launcher = Arc<
    dyn Fn(&hgl_ai_seats::proc::CmdSpec, Runtime, bool) -> hgl_ai_seats::TurnOutput + Send + Sync,
>;

/// Drive the real bridge stop channel and return a turn outcome without a process.
pub(crate) type ScriptedTurn = (
    hgl_ai_bridge::turn::Job,
    tokio::sync::oneshot::Sender<hgl_ai_bridge::turn::Outcome>,
);

struct H {
    turns: Option<tokio::sync::mpsc::UnboundedSender<ScriptedTurn>>,
    launcher: Option<Launcher>,
    _dir: tempfile::TempDir,
    root: PathBuf,
    git: Git,
    #[cfg(feature = "integration-tests")]
    seed: PathBuf,
    bus: FakeBus,
    bin: PathBuf,
    calls: PathBuf,
    cfg: Config,
    opts: Options,
    disk: Arc<FixedDisk>,
    /// Issue titles by number, as GitHub would answer; an issue not here is unknown.
    #[cfg(feature = "integration-tests")]
    titles: Arc<std::sync::Mutex<HashMap<u64, Result<String, String>>>>,
    /// The issues whose title was asked for, in order.
    #[cfg(feature = "integration-tests")]
    asked: Arc<std::sync::Mutex<Vec<u64>>>,
    title: Arc<dyn crate::IssueTitle + Send + Sync>,
    pulls: Arc<dyn crate::TaskPulls>,
    ready: Arc<dyn crate::ReadyLookup>,
    /// Pull requests as GitHub would answer; one not here is unknown.
    prs: Arc<FakePulls>,
}

/// GitHub's pull requests for a test: by number, and by the commits they contain.
#[derive(Default)]
struct FakePulls {
    by_number: std::sync::Mutex<HashMap<u64, hgl_ai_tree::clean::PrState>>,
    by_sha: std::sync::Mutex<HashMap<String, Vec<hgl_ai_tree::clean::Pull>>>,
}

impl hgl_ai_tree::clean::GitHubPulls for FakePulls {
    fn pulls_with(&self, _: &str, sha: &str) -> Option<Vec<hgl_ai_tree::clean::Pull>> {
        self.by_sha.lock().unwrap().get(sha).cloned()
    }
    fn pr_state(&self, _: &str, pr: u64) -> Option<hgl_ai_tree::clean::PrState> {
        self.by_number.lock().unwrap().get(&pr).cloned()
    }
}

#[cfg(feature = "integration-tests")]
fn landed_for(h: &H, seat_name: &str, issue: u64, review: bool) -> Note {
    let dir = h.work().join(seat_name).join(format!(
        "demo-{issue}{}",
        if review { "-review" } else { "" }
    ));
    let f = hgl_ai_tree::read_task(&dir).unwrap();
    let mut n = note(
        Kind::Landed,
        seat_name,
        issue,
        &format!("[claude] Landed: demo#{issue}"),
    );
    n.sender = seat(&h.cfg.github.controller);
    n.branch = f.branch.or_else(|| Some("review/pr".into()));
    n.head = f.head;
    n
}

#[cfg(feature = "integration-tests")]
struct Call {
    args: Vec<String>,
    cwd: String,
    env: HashMap<String, String>,
    stdin: String,
}

/// [`Trees::new`] without the host's install profile, which a turn sandbox cannot read
/// (hgl-ai#1871).
pub(crate) fn trees_of(cfg: &Config, git: Git) -> Trees {
    let layout = Layout::new(cfg.work_root().unwrap()).unwrap();
    Trees::with(layout, &cfg.host, &cfg.github, git)
}

/// Scripted turns share call counters, gates and a local bare remote across tasks.
pub(super) fn scripted_seat(
    work: &Path,
    root: &Path,
    writable: &[PathBuf],
) -> std::io::Result<hgl_ai_seatbelt::Launch> {
    use hgl_ai_seatbelt::{Launch, Mode, Network, Role};
    // Use only the test's shared state and canned CLI output, including when the
    // developer running the suite has no service account or runtime logins.
    // The bundled profile's namespaces, never the host's (hgl-ai#1871).
    let profile = hgl_ai_config::install::InstallProfile::legacy();
    let mode = if hgl_ai_seatbelt::is_console_developer(profile.namespaces())? {
        Mode::SingleUser
    } else {
        Mode::MultiUser
    };
    let mut run = Launch::new(
        Role::Seat,
        Network::Seat(4222),
        mode,
        work,
        root,
        work,
        None,
    )?;
    for path in writable.iter().skip(1) {
        run.grant(path, true)?;
    }
    run.grant(Path::new(SEAT_FIXTURES), false)?;
    Ok(run)
}

/// Tier models for the harness: synthetic fixture slugs only, never live
/// deployment names (hgl-ai#850).
fn models() -> std::collections::BTreeMap<Family, TierModels> {
    let m = |f: &str, b: &str, s: &str| TierModels {
        frontier: f.into(),
        balanced: b.into(),
        fast: s.into(),
    };
    std::collections::BTreeMap::from([
        (
            Family::Claude,
            m(
                "claude-test-frontier",
                "claude-test-balanced",
                "claude-test-fast",
            ),
        ),
        (
            Family::Gpt,
            m("gpt-test-frontier", "gpt-test-balanced", "gpt-test-fast"),
        ),
        (
            Family::Gemini,
            m(
                "gemini-test-frontier",
                "gemini-test-balanced",
                "gemini-test-fast",
            ),
        ),
        (
            Family::Kimi,
            m("kimi-test/frontier", "kimi-test/balanced", "kimi-test/fast"),
        ),
    ])
}

fn harness() -> H {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let git = git(&root);
    // The default fixtures exercise the fake bus and never need a checkout.
    #[cfg(feature = "integration-tests")]
    let (_bare, seed) = remote(&git, &root, "demo");
    let mut cfg = Config::new("build-1");
    cfg.models = models();
    cfg.github.controller = "claude".into();
    cfg.paths.work_root = root.join("work").display().to_string();
    cfg.paths.data_dir = root.join("data").display().to_string();
    cfg.github.clone_url = format!("{}/{{repo}}.git", root.display());
    let b = |runtime, family, tier, effort: Option<&str>| Binding {
        profile: None,
        runtime,
        family,
        tier: Some(tier),
        model: None,
        effort: effort.map(String::from),
    };
    cfg.seats = vec![
        SeatConfig {
            name: seat("w1"),
            role: Role::Implementor,
            binding: b(Runtime::Codex, None, Tier::Frontier, Some("high")),
            cost: None,
            qualities: Vec::new(),
            fallback: vec![b(Runtime::Agy, Some(Family::Claude), Tier::Frontier, None)],
            memcap_gb: None,
            headless: false,
        },
        SeatConfig {
            name: seat("r1"),
            role: Role::Reviewer,
            binding: b(Runtime::Claude, None, Tier::Frontier, Some("xhigh")),
            cost: None,
            qualities: Vec::new(),
            fallback: vec![],
            memcap_gb: None,
            headless: false,
        },
    ];
    cfg.validate().unwrap();
    let bin = root.join("bin");
    let calls = root.join("calls");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(root.join(".codex")).unwrap();
    std::fs::write(
        root.join(".codex/auth.json"),
        r#"{"tokens":{"access_token":"fixture"}}"#,
    )
    .unwrap();
    let mut opts = Options::from_config(&cfg);
    opts.scripted_cli_root = Some(root.clone());
    opts.fetch_wait = Duration::from_millis(100);
    opts.nak_delay = Duration::from_millis(50);
    opts.busy_retry = Duration::from_millis(200);
    // A transient checkout failure must have time to retry within eventually().
    opts.prep_retry = Duration::from_millis(300);
    opts.in_progress_every = Duration::from_millis(100);
    opts.heartbeat_every = Duration::from_millis(100);
    opts.report_every = Duration::from_secs(3600);
    std::fs::create_dir_all(root.join(".gemini/antigravity-cli")).unwrap();
    std::fs::write(
        root.join(".gemini/antigravity-cli/antigravity-oauth-token"),
        "fixture",
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".claude")).unwrap();
    std::fs::write(
        root.join(".claude/.credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fixture"}}"#,
    )
    .unwrap();
    opts.usage_sources = hgl_ai_usage::Sources {
        claude_dir: None,
        credentials: hgl_ai_usage::auth::ProbeCredentials::new(Some(&root), |_| None),
        claude: bin.join("claude-usage"),
        agy: bin.join("agy-usage"),
        codex_home: Some(root.join(".codex")),
        agy_home: Some(root.join("agy-home")),
        kimi: None,
        timeout: Duration::from_secs(10),
    };
    opts.seat_retry = Duration::from_millis(100);
    opts.turn_timeout = Duration::from_secs(20);
    opts.shutdown_grace = Duration::from_millis(300);
    opts.kill_grace = Duration::from_millis(300);
    opts.max_line = 1 << 20;
    opts.cap_method = Some(CapMethod::Rlimit);
    for rt in Runtime::ALL {
        opts.bins.insert(*rt, bin.join(rt.as_str()));
    }
    let disk = Arc::new(FixedDisk(AtomicU64::new(1000 * hgl_ai_bridge::disk::GB)));
    let titles: Arc<std::sync::Mutex<HashMap<u64, Result<String, String>>>> = Arc::default();
    let asked: Arc<std::sync::Mutex<Vec<u64>>> = Arc::default();
    let (t, a) = (titles.clone(), asked.clone());
    let title = Arc::new(move |repo: &str, issue: u64| {
        if repo != "demo" {
            return Err(format!("gh: no repository {repo}"));
        }
        a.lock().unwrap().push(issue);
        t.lock()
            .unwrap()
            .get(&issue)
            .cloned()
            .unwrap_or_else(|| Err("gh: Could not resolve to an issue".into()))
    });
    let h = H {
        turns: None,
        launcher: None,
        _dir: dir,
        root,
        git,
        #[cfg(feature = "integration-tests")]
        seed,
        bus: FakeBus::default(),
        bin,
        calls,
        cfg,
        opts,
        disk,
        #[cfg(feature = "integration-tests")]
        titles,
        #[cfg(feature = "integration-tests")]
        asked,
        title,
        pulls: Arc::new(hgl_ai_tree::stale::Unknown),
        ready: Arc::new(hgl_ai_tree::stale::Unknown),
        prs: Arc::default(),
    };
    for rt in ["claude", "codex", "agy"] {
        h.script(rt, "echo no fake set >&2; exit 9");
    }
    h
}

impl H {
    /// Keep the first scripted turn running until the test writes a line.
    #[cfg(feature = "integration-tests")]
    fn gate_first_turn(
        &self,
    ) -> (
        hgl_ai_test_hub::signal::Signal,
        hgl_ai_test_hub::signal::Gate,
    ) {
        let path = self.calls.join("first-turn.fifo");
        let started = hgl_ai_test_hub::signal::Signal::new(&self.calls.join("first-turn.started"));
        let gate = hgl_ai_test_hub::signal::Gate::new(&path);
        self.script(
            "codex",
            &format!(
                "if [ \"$n\" = 1 ]; then echo ready > '{}'; read -r _ < '{}'; fi\ncat '{}'",
                self.calls.join("first-turn.started").display(),
                path.display(),
                fixture("codex-ok.jsonl")
            ),
        );
        (started, gate)
    }

    /// A fake CLI: records its args, cwd, environment and stdin, then runs `body` (with
    /// `$n` its call number).
    fn script(&self, rt: &str, body: &str) {
        let c = self.calls.join(rt);
        std::fs::create_dir_all(&c).unwrap();
        let text = format!(
            r#"#!/bin/sh
if [ "$1" = models ]; then echo fixture-model; exit; fi
C='{c}'
n=1
while ! mkdir "$C/$n" 2>/dev/null; do
    [ -d "$C/$n" ] || exit 1
    n=$((n+1))
done
d="$C/$n"
printf '%s\n' "$@" > "$d/args"
pwd > "$d/cwd"
printf '%s\n' "TMPDIR=$TMPDIR" "CARGO_TARGET_DIR=$CARGO_TARGET_DIR" \
    "HGL_AI_TASK_DIR=$HGL_AI_TASK_DIR" "HGL_AI_SEAT=$HGL_AI_SEAT" \
    "HGL_AI_ROLE=$HGL_AI_ROLE" "HGL_AI_RUNBOOK_REVISION=${{HGL_AI_RUNBOOK_REVISION-}}" \
    "AGY_CLI_FORCE_FILE_TOKEN_STORAGE=${{AGY_CLI_FORCE_FILE_TOKEN_STORAGE-}}" > "$d/env"
cat > "$d/stdin" && touch "$d/ready" || exit 1
{body}
"#,
            c = c.display()
        );
        let p = self.bin.join(rt);
        std::fs::write(&p, text).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn ready_call_dirs(&self, rt: &str) -> impl Iterator<Item = PathBuf> {
        let c = self.calls.join(rt);
        (1..)
            .map(move |i| c.join(i.to_string()))
            .take_while(|d| d.is_dir())
            .filter(|d| d.join("ready").exists())
    }

    #[cfg(feature = "integration-tests")]
    fn calls(&self, rt: &str) -> Vec<Call> {
        self.ready_call_dirs(rt)
            .filter_map(|d| {
                let args = std::fs::read_to_string(d.join("args"))
                    .ok()?
                    .lines()
                    .map(String::from)
                    .collect();
                let cwd = std::fs::read_to_string(d.join("cwd"))
                    .ok()?
                    .trim()
                    .to_string();
                let env = std::fs::read_to_string(d.join("env"))
                    .ok()?
                    .lines()
                    .filter_map(|l| {
                        l.split_once('=')
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                    })
                    .collect();
                let stdin = std::fs::read_to_string(d.join("stdin")).ok()?;
                Some(Call {
                    args,
                    cwd,
                    env,
                    stdin,
                })
            })
            .collect()
    }

    #[cfg(feature = "integration-tests")]
    fn slow_claude_usage(&mut self) {
        self.opts.usage_sources.timeout = Duration::from_secs(60);
        self.script(
            "claude-usage",
            &format!(
                r#"case "$*" in
  'auth status')
    while [ -f '{dir}/hold-auth' ]; do sleep 0.05; done
    printf '%s\n' '{{"loggedIn":true,"orgId":"test-org","email":"usage@example.test","planTier":"max"}}'
    ;;
  '-p /usage')
    while [ ! -f '{dir}/release-probe' ]; do sleep 0.05; done
    printf '%s\n' 'Current week (all models): 20% used'
    ;;
  *) exit 2 ;;
esac"#,
                dir = self.root.display()
            ),
        );
    }

    #[cfg(feature = "integration-tests")]
    fn claude_usage_calls(&self, args: [&str; 2]) -> usize {
        self.calls("claude-usage")
            .iter()
            .filter(|call| call.args == args)
            .count()
    }

    fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    fn start(
        &self,
        only: &[&str],
    ) -> (
        watch::Sender<RunState>,
        tokio::task::JoinHandle<hgl_ai_bridge::Result<()>>,
    ) {
        self.start_with(&self.cfg, only)
    }

    /// The configuration of another host, `host`, on the same hub: its own work root and
    /// data directory.
    #[cfg(feature = "integration-tests")]
    fn other_host(&self, host: &str) -> Config {
        let mut cfg = self.cfg.clone();
        cfg.host = host.into();
        cfg.paths.work_root = self.root.join(host).join("work").display().to_string();
        cfg.paths.data_dir = self.root.join(host).join("data").display().to_string();
        cfg
    }

    fn start_with(
        &self,
        cfg: &Config,
        only: &[&str],
    ) -> (
        watch::Sender<RunState>,
        tokio::task::JoinHandle<hgl_ai_bridge::Result<()>>,
    ) {
        let bridge = self.bridge(cfg, self.bus.clone());
        let (tx, rx) = watch::channel(RunState::Serving);
        let only: Vec<Seat> = only.iter().map(|s| seat(s)).collect();
        let h = tokio::spawn(async move { bridge.run(&only, rx).await });
        (tx, h)
    }

    fn bridge<B: hgl_ai_bridge::BusApi>(&self, cfg: &Config, bus: B) -> Arc<Bridge<B>> {
        let trees = Trees::with(
            Layout::new(cfg.paths.work_root.clone()).unwrap(),
            &cfg.host,
            &cfg.github,
            self.git.clone(),
        );
        let deps = Deps {
            closed: Arc::new(|_: &str, _: u64, _: bool| None),
            pr: self.prs.clone(),
            title: self.title.clone(),
            pulls: self.pulls.clone(),
            ready: self.ready.clone(),
        };
        let mut service = Service::new(trees, deps);
        let hooks = Arc::get_mut(&mut service).unwrap();
        hooks.turns = self.turns.clone();
        hooks.launcher = self.launcher.clone();
        Bridge::new(
            cfg.clone(),
            bus,
            service,
            self.disk.clone(),
            self.opts.clone(),
        )
    }
}

#[cfg(feature = "integration-tests")]
async fn stop(tx: watch::Sender<RunState>, h: tokio::task::JoinHandle<hgl_ai_bridge::Result<()>>) {
    tx.send(RunState::Shutdown).unwrap();
    tokio::time::timeout(Duration::from_secs(15), h)
        .await
        .expect("bridge stops")
        .unwrap()
        .unwrap();
}

#[cfg(feature = "integration-tests")]
async fn eventually(what: &str, f: impl Fn() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(
            std::time::Instant::now() < end,
            "timed out waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `eventually` under paused Tokio time (hgl-ai#309): advance the clock by `STEP` per
/// poll until `f` holds, and return the virtual time advanced. Between steps the test
/// yields and sleeps briefly so child processes (Git, the scripted CLIs) make real
/// progress. A hung condition fails at the virtual limit instead of hanging: that bound
/// is the outer watchdog, not a wall-clock assertion.
#[cfg(feature = "integration-tests")]
async fn paused_until(what: &str, f: impl Fn() -> bool) -> Duration {
    const STEP: Duration = Duration::from_millis(10);
    const LIMIT: Duration = Duration::from_secs(30);
    let mut advanced = Duration::ZERO;
    while !f() {
        assert!(advanced < LIMIT, "timed out waiting for: {what} (virtual)");
        tokio::time::advance(STEP).await;
        advanced += STEP;
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(2));
    }
    advanced
}

/// Advance paused Tokio time by `d` and let the bridge settle its wake-ups: the virtual
/// replacement for a fixed wall-clock sleep that asserted absence of behavior. The clock
/// advances in small steps with a yield between each, so the bridge can run its whole
/// chain of ready awaits (a single advance would only fire the timers).
#[cfg(feature = "integration-tests")]
async fn settle(d: Duration) {
    let mut left = d;
    while left > Duration::ZERO {
        let step = left.min(Duration::from_millis(10));
        tokio::time::advance(step).await;
        left -= step;
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Wait for the bridge task to finish on its own under paused time (a handover deadline,
/// a lost lease), advancing the clock until it does: the join without a shutdown send.
#[cfg(feature = "integration-tests")]
async fn join_paused(what: &str, h: tokio::task::JoinHandle<hgl_ai_bridge::Result<()>>) {
    let mut advanced = Duration::ZERO;
    while !h.is_finished() {
        assert!(
            advanced < Duration::from_secs(30),
            "timed out waiting for: {what} (virtual)"
        );
        tokio::time::advance(Duration::from_millis(50)).await;
        advanced += Duration::from_millis(50);
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(2));
    }
    h.await.unwrap().unwrap();
}

/// `stop` under paused Tokio time: the shutdown grace and kill timers fire as the clock
/// advances, while the child processes still take real time to die.
#[cfg(feature = "integration-tests")]
async fn stop_paused(
    tx: watch::Sender<RunState>,
    h: tokio::task::JoinHandle<hgl_ai_bridge::Result<()>>,
) {
    tx.send(RunState::Shutdown).unwrap();
    let mut advanced = Duration::ZERO;
    while !h.is_finished() {
        assert!(advanced < Duration::from_secs(30), "bridge stops (virtual)");
        tokio::time::advance(Duration::from_millis(50)).await;
        advanced += Duration::from_millis(50);
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(2));
    }
    h.await.unwrap().unwrap();
}

/// Let the outstanding pull finish after shutdown. A second seat's running
/// child can keep Tokio's blocking pool busy and inhibit automatic advancement.
async fn stop_after_fetch(
    tx: watch::Sender<RunState>,
    h: tokio::task::JoinHandle<hgl_ai_bridge::Result<()>>,
) {
    tx.send(RunState::Shutdown).unwrap();
    tokio::task::yield_now().await;
    tokio::time::advance(hgl_ai_bridge::FETCH_POLL).await;
    h.await.unwrap().unwrap();
}

/// Hold a file outside the tree open and locked in a separate process until
/// the test closes its pipe. A successful exit proves cleanup left it alone.
#[cfg(feature = "integration-tests")]
fn unrelated_holder(path: &Path) -> std::process::Child {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.try_lock().unwrap();
    std::process::Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .stdout(file)
        .spawn()
        .unwrap()
}

/// `FileLock::turn` under paused Tokio time: poll while advancing the clock, so
/// a lock the bridge holds between retries is taken without the patient retries hanging
/// on unfired timer sleeps.
#[cfg(feature = "integration-tests")]
async fn turn_lock_paused(path: &std::path::Path) -> FileLock {
    let mut advanced = Duration::ZERO;
    loop {
        if let Some(l) = FileLock::try_turn(path.parent().unwrap().parent().unwrap(), path).unwrap()
        {
            return l;
        }
        assert!(
            advanced < Duration::from_secs(30),
            "turn lock {} stays held (virtual)",
            path.display()
        );
        tokio::time::advance(Duration::from_millis(10)).await;
        advanced += Duration::from_millis(10);
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn note(kind: Kind, to: &str, issue: u64, body: &str) -> Note {
    let mut n = Note::new(seat("claude"), seat(to), kind, body);
    n.repo = Some("demo".into());
    n.issue = issue;
    if kind.needs_head() {
        n.head = Some("a".repeat(40));
    }
    n
}

#[cfg(feature = "integration-tests")]
use hgl_ai_bridge::proc::alive;

/// Every log line of the test binary, for tests that check what the bridge logs; set once.
#[cfg(feature = "integration-tests")]
fn logs() -> &'static Arc<std::sync::Mutex<Vec<u8>>> {
    static LOGS: std::sync::OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> = std::sync::OnceLock::new();
    LOGS.get_or_init(|| {
        #[derive(Clone)]
        struct W(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for W {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Arc::<std::sync::Mutex<Vec<u8>>>::default();
        let w = W(buf.clone());
        let _ = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || w.clone())
            .try_init();
        buf
    })
}

#[cfg(feature = "integration-tests")]
fn logged(text: &str) -> Vec<String> {
    String::from_utf8_lossy(&logs().lock().unwrap())
        .lines()
        .filter(|l| l.contains(text))
        .map(String::from)
        .collect()
}

/// A question to `to` whose encoded note is one byte under the bus's limit, its body full
/// of what JSON escapes.
#[cfg(feature = "integration-tests")]
fn near_limit(to: &str) -> Note {
    let mk = |b: String| Note::new(seat("claude"), seat(to), Kind::Question, b);
    let size = |n: &Note| serde_json::to_vec(n).unwrap().len();
    let limit = hgl_ai_bus::MAX_NOTE_BYTES - 1;
    let line = "a line with \"quotes\", a \\ backslash, a\ttab, é and 日本\n";
    let per = serde_json::to_string(line).unwrap().len() - 2;
    let mut body = line.repeat((limit - size(&mk(String::new()))) / per - 1);
    // Padded before the last newline, which `Note::new` would otherwise add.
    let pad = limit - size(&mk(body.clone()));
    body.pop();
    body.push_str(&"x".repeat(pad));
    body.push('\n');
    let n = mk(body);
    assert_eq!(size(&n), limit);
    n
}

/// A fake `codex` whose turns after the first write their pid to `pid` and wait for `go`.
#[cfg(feature = "integration-tests")]
fn held_after_the_first(h: &H) -> (PathBuf, PathBuf) {
    let (pid, gate) = (h.calls.join("pid"), h.calls.join("go"));
    h.script(
        "codex",
        &format!(
            "if [ \"$n\" -ge 2 ]; then echo $$ > '{p}.new' && mv '{p}.new' '{p}'; while [ ! -e '{g}' ]; do sleep 0.05; done; fi\ncat '{f}'",
            p = pid.display(),
            g = gate.display(),
            f = fixture("codex-ok.jsonl")
        ),
    );
    (pid, gate)
}

#[cfg(feature = "integration-tests")]
fn pid_in(p: &std::path::Path) -> i32 {
    std::fs::read_to_string(p).unwrap().trim().parse().unwrap()
}

/// hgl-ai#65: the hub stalls silently, so every refresh hangs until it times out (`every`).
/// The refreshes run at once, so with any number of seats each stops before its lease can
/// expire. Measure each seat from its last confirmed write to its actual stop, rather than
/// from the stall to when the test happens to observe all the notices.
async fn hanging_refreshes_stop_every_seat_before_its_lease_can_expire(n: usize) {
    let mut h = harness();
    let max_age = Duration::from_secs(3);
    let every = max_age / 6;
    h.bus.set_lease_max_age(max_age);
    h.opts.heartbeat_every = every;
    let names: Vec<String> = (1..=n).map(|i| format!("w{i}")).collect();
    let w = h.cfg.seats[0].clone();
    h.cfg.seats = names
        .iter()
        .map(|name| {
            let mut s = w.clone();
            s.name = seat(name);
            s
        })
        .collect();
    h.cfg.validate().unwrap();
    let only: Vec<&str> = names.iter().map(String::as_str).collect();
    let (tx, j) = h.start(&only);
    h.bus
        .until("every seat served", || {
            h.bus.last_host().is_some_and(|r| r.seats.len() == n)
                && names
                    .iter()
                    .all(|s| h.bus.lease_holder(&format!("seat.{s}")).is_some())
        })
        .await;
    let confirmed = h.bus.refresh_hangs(true);
    h.bus
        .until("every seat stopped", || {
            let told = h.bus.sent_containing("was not refreshed for");
            names
                .iter()
                .all(|s| told.iter().any(|t| t.sender.as_str() == s))
        })
        .await;
    let stops = h.bus.lease_stops();
    for name in &names {
        let last = confirmed[&format!("seat.{name}")];
        let (start, end) = stops[&seat(name)];
        let start = start.duration_since(last);
        let end = end.expect("seat stopped").duration_since(last);
        assert!(
            start >= max_age / 2,
            "{name}: stopped too early after {start:?}"
        );
        assert!(
            end < max_age,
            "{name}: stopped after {end:?}, when its lease could have expired"
        );
    }
    h.bus.refresh_hangs(false);
    stop_after_fetch(tx, j).await;
}

// The mixed suites feature-gate cases that depend on agent processes.
mod leases;
mod priority;
mod soft_limit;

// These fixtures wait on real Git or agent processes, including hold recovery
// cases whose hold polling itself uses paused Tokio time.
#[cfg(feature = "integration-tests")]
mod build_receipts;
#[cfg(feature = "integration-tests")]
mod class;
#[cfg(feature = "integration-tests")]
mod clean;
#[cfg(feature = "integration-tests")]
mod controller;
#[cfg(feature = "integration-tests")]
mod controller_delivery;
#[cfg(feature = "integration-tests")]
mod disk;
#[cfg(feature = "integration-tests")]
mod ends;
#[cfg(feature = "integration-tests")]
mod failover;
#[cfg(feature = "integration-tests")]
mod hold;
#[cfg(feature = "integration-tests")]
mod kimi;
#[cfg(feature = "integration-tests")]
mod provider;
#[cfg(feature = "integration-tests")]
mod registry;
#[cfg(feature = "integration-tests")]
mod reuse;
#[cfg(feature = "integration-tests")]
mod trees;
#[cfg(feature = "integration-tests")]
mod turns;
#[cfg(feature = "integration-tests")]
mod work;
