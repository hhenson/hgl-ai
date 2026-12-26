//! Running one turn's command under the cap (`hgl-ai-cap`).
//!
//! The agent inherits the open turn lock and reads the prompt through a pipe.
//! The lock stays held while the agent lives, even if the bridge itself died:
//! a second turn in that directory cannot start. Stdout is read line by line under a hard
//! per-line bound.
//! Whatever ends the turn (exit, time or memory limit, stop, shutdown, a panic in the
//! bridge) the cap's [`Stopper`] ends the tree, and [`run`] then kills any leftover and
//! reports whether it could verify that none is left.
//!
//! The leftovers of a turn are the processes of its process group (the cap starts the
//! agent as a group leader), and on Linux also those of its cgroup (the turn's slice, which
//! holds the agent's scope and the scopes of the caps it runs), those holding the turn lock,
//! and those carrying its environment marker `HGL_AI_TURN`. Elsewhere (macOS) the group and
//! the turn lock's holders (`lsof`) are what is found.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hgl_ai_cap::{CapCommand, CapSpec, Method, Stopper, turn_slice};
use hgl_ai_proto::Runtime;
use hgl_ai_usage::{auth::ProbeCredentials, unattended};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// The environment marker of a turn's processes.
pub const MARKER: &str = "HGL_AI_TURN";

pub mod children;

// argv[3] of the lock shell identifies the boundary above the agent.
const TURN_SHELL: &str = "hgl-ai-turn";

/// Environment variable for the per-turn bridge note credential.
pub const NOTE_TOKEN_ENV: &str = "HGL_AI_NOTE_TOKEN";

/// Input held open by the agent for the lifetime of a turn.
pub trait TurnLock: Sync {
    /// Write the prompt and return an input descriptor that keeps the lock held.
    fn input(&self, input: &[u8]) -> std::io::Result<std::fs::File>;
    /// An independent open of the same file for holder listings after cancellation.
    /// Keeping this descriptor must not keep the flock held.
    fn listing_file(&self) -> Option<Arc<std::fs::File>>;
    /// The lock path for diagnostics and systems that find holders by name.
    fn path(&self) -> &std::path::Path;
}

/// A command to start.
#[derive(Clone, PartialEq, Eq)]
pub struct CmdSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// Start with only the supplied environment and unattended runtime settings.
    pub isolated: bool,
    pub cwd: PathBuf,
    /// Prompt bytes delivered on a pipe, then EOF.
    pub input: Vec<u8>,
}

impl std::fmt::Debug for CmdSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CmdSpec")
            .field("program", &self.program)
            .field("args", &"[omitted]")
            .field("env", &"[omitted]")
            .field("isolated", &self.isolated)
            .field("cwd", &self.cwd)
            .field("input", &"[omitted]")
            .finish()
    }
}

/// Literal values to remove before output reaches any consumer.
#[derive(Clone, Default)]
pub struct Masker {
    secrets: Vec<Vec<u8>>,
}
impl Masker {
    pub fn add(&mut self, value: &[u8]) {
        // A value under the secret minimum (hgl-ai#1129) is never masked from any source:
        // it carries no real secret, and its literal would eat ordinary output — session
        // ids included (a `CLAUDE_CODE_ATTRIBUTION_HEADER=0` redacted every `0`).
        if value.len() < hgl_ai_config::provider::MIN_SECRET_BYTES {
            return;
        }
        if !self.secrets.iter().any(|s| s == value) {
            self.secrets.push(value.to_vec());
            self.secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        }
    }
    fn output(&self, input: &mut Vec<u8>, eof: bool) -> Vec<u8> {
        let longest = self.secrets.first().map_or(1, Vec::len);
        let safe = if eof {
            input.len()
        } else {
            input.len().saturating_sub(longest - 1)
        };
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < safe {
            if let Some(secret) = self.secrets.iter().find(|s| input[pos..].starts_with(s)) {
                out.extend_from_slice(b"[redacted]");
                pos += secret.len();
            } else {
                out.push(input[pos]);
                pos += 1;
            }
        }
        input.drain(..pos);
        out
    }
    pub fn line(&self, line: &str) -> String {
        String::from_utf8_lossy(&self.output(&mut line.as_bytes().to_vec(), true)).into_owned()
    }
}
fn secret_key(key: &std::ffi::OsStr) -> bool {
    matches!(
        key.to_str(),
        Some(
            "GH_TOKEN"
                | "GITHUB_TOKEN"
                | "CLAUDE_CODE_OAUTH_TOKEN"
                | "ANTHROPIC_API_KEY"
                | "ANTHROPIC_AUTH_TOKEN"
                | "OPENAI_API_KEY"
                | "GEMINI_API_KEY"
                // The per-turn note send bearer token (hgl-ai#475): a child that prints
                // it must not put a usable turn credential in the captured output.
                | NOTE_TOKEN_ENV
        )
    )
}
fn launch_masker(policy: AgentEnv, spec: &CmdSpec) -> Masker {
    let mut masker = Masker::default();
    if !spec.isolated {
        for (key, value) in std::env::vars_os() {
            if policy.allows(&key) && secret_key(&key) {
                masker.add(value.to_string_lossy().as_bytes());
            }
        }
    }
    for (key, value) in &spec.env {
        if secret_key(key) {
            masker.add(value.to_string_lossy().as_bytes());
        }
    }
    masker
}

/// A request to stop a running turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    None,
    /// The task ended (`landed`, `closed`): stop now.
    Now,
    /// The controller answered the current soft-limit warning with `end`.
    SoftLimitEnd(String),
    /// Shutdown: let it finish within the grace, then stop it.
    Graceful(Duration),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// The command exited by itself (128 + N when signal N ended it).
    Exited(i32),
    TimedOut,
    /// The cap's memory limit was reached.
    MemoryCap,
    /// Stopped because its task ended.
    Stopped,
    /// Stopped through the normal process cleanup after the controller's `end` answer.
    ControllerEnded(String),
    /// Still running when the shutdown grace ran out.
    ShutdownKilled,
    /// Not started this time; a retry may start it.
    SpawnFailed(String),
    /// Can never start as given: the program is missing or not executable, or the command
    /// line is over the system's limit (`E2BIG`). A retry fails alike.
    CannotStart(String),
}

impl Ended {
    pub fn success(&self) -> bool {
        *self == Ended::Exited(0)
    }
}

#[derive(Debug)]
pub struct Run {
    pub ended: Ended,
    /// The last bytes of stderr.
    pub stderr_tail: String,
    /// Stdout lines longer than the bound, skipped.
    pub long_lines: usize,
    /// False if a process survived or cleanup could not verify its exit.
    pub reaped: bool,
}

/// Limits of one run.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub mem_bytes: u64,
    /// Cores' time of the whole turn, where it runs in a slice; `None` for no limit.
    pub cpus: Option<u32>,
    /// The turn's original hard deadline, including launch and login checks.
    pub deadline: Instant,
    /// TERM to KILL.
    pub kill_grace: Duration,
    /// Longest stdout line kept; longer lines are skipped.
    pub max_line: usize,
    /// The cap method; `None` detects it.
    pub method: Option<Method>,
}

/// How to find the processes of one turn.
#[derive(Debug, Clone, Default)]
pub struct TreeId {
    /// Only present while a locked turn's command is running.
    pub turn_root: Option<children::Root>,
    /// The cap's cgroup directory: the turn's slice, or its scope when there is no slice.
    pub cgroup: Option<PathBuf>,
    /// An open file for identity checks during the listing, including after a panic.
    pub lock: Option<Arc<std::fs::File>>,
    /// The turn lock's path, for systems that find its holders by name (`lsof`).
    pub lock_path: Option<PathBuf>,
    /// The value of [`MARKER`] in the turn's environment.
    pub marker: Option<String>,
    /// The process group the agent leads.
    pub pgid: Option<i32>,
}

impl TreeId {
    fn lock_id(&self) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = self.lock.as_ref()?.metadata().ok()?;
        Some((meta.dev(), meta.ino()))
    }
}

/// Where a running turn publishes its [`TreeId`], so a caller can reap it after a panic.
pub type TreeSlot = Arc<Mutex<Option<TreeId>>>;

const STDERR_TAIL: usize = 16 * 1024;
const DRAIN: Duration = Duration::from_secs(2);
const REAP_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
pub enum AgentLaunch<'a> {
    Host,
    Seat(Option<&'a hgl_ai_seatbelt::Launch>),
    Screen(Option<&'a hgl_ai_seatbelt::Launch>),
}

pub enum Auth<'a> {
    Native(&'a ProbeCredentials),
    Provider(&'a hgl_ai_config::provider::ProviderEnv),
    Login(&'a ProbeCredentials),
    /// A `CLAUDE_CODE_OAUTH_TOKEN` from a profile's `oauth_token_file` (hgl-ai#1260).
    Token(&'a hgl_ai_config::provider::OauthToken),
}

/// Start a headless model only after its noninteractive login check succeeds.
#[allow(clippy::too_many_arguments)]
pub async fn run_agent(
    runtime: Runtime,
    auth: Auth<'_>,
    spec: &CmdSpec,
    extra_masker: &Masker,
    launch: AgentLaunch<'_>,
    limits: Limits,
    stop: watch::Receiver<Stop>,
    lock: Option<&dyn TurnLock>,
    marker: &str,
    slot: Option<&TreeSlot>,
    on_line: impl FnMut(&str) + Send,
    out_log: Option<std::fs::File>,
    err_log: Option<std::fs::File>,
) -> Run {
    let (sandbox, env) = match launch {
        AgentLaunch::Host => (None, AgentEnv::Host),
        AgentLaunch::Seat(sandbox)
            if matches!(auth, Auth::Provider(_) | Auth::Login(_) | Auth::Token(_)) =>
        {
            (sandbox, AgentEnv::Provider)
        }
        AgentLaunch::Seat(sandbox) => (sandbox, AgentEnv::Seat(runtime)),
        AgentLaunch::Screen(sandbox) => (sandbox, AgentEnv::Screen),
    };
    let mut masker = launch_masker(env, spec);
    if let Auth::Provider(provider) = &auth {
        for secret in provider.secrets() {
            masker.add(secret.as_bytes());
        }
    }
    if let Auth::Token(token) = &auth {
        masker.add(token.value().as_bytes());
    }
    for secret in &extra_masker.secrets {
        masker.add(secret);
    }
    if let Some(why) = missing_program(spec) {
        return not_started(Ended::CannotStart(why));
    }
    if runtime == Runtime::Kimi {
        if !matches!(launch, AgentLaunch::Seat(_)) {
            return not_started(Ended::CannotStart("Kimi requires a seat launch".into()));
        }
        if let Err(why) = super::adapter::kimi::check_prompt(&spec.input) {
            return not_started(Ended::CannotStart(why.into()));
        }
    }
    let probe = match auth {
        Auth::Native(credentials) | Auth::Login(credentials) => {
            match unattended::auth_probe(credentials, runtime) {
                Ok(probe) => probe,
                Err(why) => return not_started(Ended::SpawnFailed(why.into())),
            }
        }
        Auth::Provider(_) | Auth::Token(_)
            if runtime == Runtime::Claude && matches!(launch, AgentLaunch::Seat(_)) =>
        {
            None
        }
        Auth::Token(_) => {
            return not_started(Ended::CannotStart(
                "OAuth token requires a Claude seat".into(),
            ));
        }
        Auth::Provider(_) => {
            return not_started(Ended::CannotStart("provider requires a Claude seat".into()));
        }
    };
    if let Some(arg) = probe {
        let probe = CmdSpec {
            program: spec.program.clone(),
            cwd: spec.cwd.clone(),
            env: spec.env.clone(),
            isolated: spec.isolated,
            args: vec![arg.into()],
            input: Vec::new(),
        };
        let probe = match sandbox_spec(&probe, sandbox) {
            Ok(probe) => probe,
            Err(e) => return not_started(Ended::CannotStart(format!("Seatbelt seat: {e}"))),
        };
        let mut has_models = false;
        let check = run_with_env(
            env,
            &probe,
            &masker,
            Limits {
                deadline: limits
                    .deadline
                    .min(Instant::now() + Duration::from_secs(20)),
                ..limits
            },
            stop.clone(),
            lock,
            marker,
            slot,
            |line| has_models |= unattended::agy_has_models(true, line.as_bytes()),
            None,
            None,
        )
        .await;
        if !matches!(check.ended, Ended::Exited(_)) || !check.reaped {
            return Run {
                stderr_tail: String::new(),
                ..check
            };
        }
        if !check.ended.success() || !has_models {
            return not_started(Ended::SpawnFailed("not signed in".into()));
        }
    }
    match &*stop.borrow() {
        // The role accepted this end before the deadline. Probe cleanup can
        // cross the deadline before we reach the launch handoff.
        Stop::SoftLimitEnd(why) => return not_started(Ended::ControllerEnded(why.clone())),
        _ if Instant::now() >= limits.deadline => return not_started(Ended::TimedOut),
        Stop::Now | Stop::Graceful(_) => return not_started(Ended::Stopped),
        Stop::None => {}
    }
    let spec = match sandbox_spec(spec, sandbox) {
        Ok(spec) => spec,
        Err(e) => return not_started(Ended::CannotStart(format!("Seatbelt seat: {e}"))),
    };
    run_with_env(
        env, &spec, &masker, limits, stop, lock, marker, slot, on_line, out_log, err_log,
    )
    .await
}

fn sandbox_spec<'a>(
    spec: &'a CmdSpec,
    sandbox: Option<&hgl_ai_seatbelt::Launch>,
) -> std::io::Result<std::borrow::Cow<'a, CmdSpec>> {
    let Some(sandbox) = sandbox else {
        return Ok(std::borrow::Cow::Borrowed(spec));
    };
    let wrapper = sandbox.command(&spec.program)?;
    let mut wrapped = spec.clone();
    wrapped.program = wrapper.get_program().into();
    wrapped.args = wrapper
        .get_args()
        .map(OsString::from)
        .chain(spec.args.iter().cloned())
        .collect();
    wrapped.env.extend(sandbox.env.iter().cloned());
    Ok(std::borrow::Cow::Owned(wrapped))
}

/// Run `spec` under the cap; see the module notes. `marker` tags the turn's processes.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    spec: &CmdSpec,
    limits: Limits,
    stop: watch::Receiver<Stop>,
    lock: Option<&dyn TurnLock>,
    marker: &str,
    slot: Option<&TreeSlot>,
    on_line: impl FnMut(&str) + Send,
    out_log: Option<std::fs::File>,
    err_log: Option<std::fs::File>,
) -> Run {
    run_with_env(
        AgentEnv::Host,
        spec,
        &launch_masker(AgentEnv::Host, spec),
        limits,
        stop,
        lock,
        marker,
        slot,
        on_line,
        out_log,
        err_log,
    )
    .await
}

#[derive(Clone, Copy)]
enum AgentEnv {
    Host,
    Seat(Runtime),
    Provider,
    Screen,
}

impl AgentEnv {
    fn allows(self, key: &std::ffi::OsStr) -> bool {
        let key = key.to_str().unwrap_or("");
        if matches!(
            key,
            "PATH" | "LANG" | "LC_ALL" | "HOME" | "TMPDIR" | "USER" | "LOGNAME" | "DEVELOPER_DIR"
        ) {
            return true;
        }
        match self {
            Self::Host => true,
            Self::Screen => key == "CLAUDE_CONFIG_DIR",
            // A provider, login profile or token turn carries its own credentials in the
            // spec: no inherited login of any runtime reaches it (hgl-ai#2453).
            Self::Provider if cfg!(target_os = "linux") => {
                !key.starts_with("ANTHROPIC_")
                    && !matches!(
                        key,
                        "CLAUDE_CONFIG_DIR"
                            | "CLAUDE_CODE_OAUTH_TOKEN"
                            | "CODEX_HOME"
                            | "OPENAI_API_KEY"
                            | "CODEX_API_KEY"
                    )
            }
            Self::Provider => matches!(key, "GH_TOKEN" | "GITHUB_TOKEN"),
            Self::Seat(_) if matches!(key, "GH_TOKEN" | "GITHUB_TOKEN") => true,
            Self::Seat(Runtime::Claude) => matches!(
                key,
                "CLAUDE_CONFIG_DIR"
                    | "CLAUDE_CODE_OAUTH_TOKEN"
                    | "ANTHROPIC_API_KEY"
                    | "ANTHROPIC_AUTH_TOKEN"
            ),
            // Both keys count as a native codex login at preflight (hgl-ai#2453).
            Self::Seat(Runtime::Codex) => {
                matches!(key, "CODEX_HOME" | "OPENAI_API_KEY" | "CODEX_API_KEY")
            }
            Self::Seat(Runtime::Agy) => {
                matches!(key, "GEMINI_API_KEY" | "AGY_CLI_FORCE_FILE_TOKEN_STORAGE")
            }
            Self::Seat(Runtime::Kimi) => {
                // On macOS the Seatbelt profile supplies its own tool paths.
                matches!(key, "KIMI_CODE_HOME" | "HGL_AI_CONFIG")
                    || (cfg!(target_os = "linux")
                        && matches!(
                            key,
                            "CARGO_HOME"
                                | "RUSTUP_HOME"
                                | "GH_CONFIG_DIR"
                                | "GIT_CONFIG_GLOBAL"
                                | "XDG_CONFIG_HOME"
                                | "XDG_RUNTIME_DIR"
                                | "DBUS_SESSION_BUS_ADDRESS"
                        ))
            }
        }
    }
}

fn configure_child_env(
    cmd: &mut Command,
    policy: AgentEnv,
    spec: &CmdSpec,
    filtered_inherited: Option<impl Iterator<Item = OsString>>,
) {
    if let Some(inherited) = filtered_inherited
        && !matches!(policy, AgentEnv::Host)
    {
        // CapCommand replays explicit environment edits when creating the child.
        for key in inherited {
            if !policy.allows(&key) {
                cmd.env_remove(key);
            }
        }
    }
    // Apply the unattended policy last, including inside the isolated env -i.
    if spec.isolated {
        cmd.arg("-i");
        for (key, value) in &spec.env {
            let mut assignment = key.clone();
            assignment.push("=");
            assignment.push(value);
            cmd.arg(assignment);
        }
        for (key, value) in unattended::ENV {
            cmd.arg(format!("{key}={value}"));
        }
    } else {
        cmd.envs(spec.env.iter().map(|(key, value)| (key, value)));
    }
    cmd.envs(unattended::ENV.iter().copied());
}

#[allow(clippy::too_many_arguments)]
async fn run_with_env(
    env: AgentEnv,
    spec: &CmdSpec,
    masker: &Masker,
    limits: Limits,
    mut stop: watch::Receiver<Stop>,
    lock: Option<&dyn TurnLock>,
    marker: &str,
    slot: Option<&TreeSlot>,
    mut on_line: impl FnMut(&str) + Send,
    mut out_log: Option<std::fs::File>,
    err_log: Option<std::fs::File>,
) -> Run {
    if let Some(why) = missing_program(spec) {
        return not_started(Ended::CannotStart(why));
    }
    // For a locked turn the cap inherits the lock on fd 0 even through
    // systemd-run. Retain it on fd 9 while piping the finite prompt to the CLI.
    let kimi = matches!(env, AgentEnv::Seat(Runtime::Kimi));
    let program = if lock.is_some() || kimi {
        std::path::Path::new("/bin/sh")
    } else if spec.isolated {
        std::path::Path::new("/usr/bin/env")
    } else {
        &spec.program
    };
    let mut cmd = match unattended::command(program) {
        Ok(cmd) => cmd,
        Err(_) => return not_started(Ended::SpawnFailed("cannot prepare CLI".into())),
    };
    if kimi {
        let prompt_arg = super::adapter::kimi::PROMPT_ARG;
        let script = if lock.is_some() {
            format!("exec 9<&0; {prompt_arg}")
        } else {
            prompt_arg.to_owned()
        };
        cmd.arg("-c").arg(script).arg(TURN_SHELL);
    } else if lock.is_some() {
        cmd.args([
            "-c",
            r#"exec 9<&0; /bin/cat <&9 | "$@"; exit "$?""#,
            TURN_SHELL,
        ]);
    }
    if spec.isolated && (lock.is_some() || kimi) {
        cmd.arg("/usr/bin/env");
    }
    configure_child_env(
        &mut cmd,
        env,
        spec,
        (kimi || matches!(env, AgentEnv::Provider) || cfg!(target_os = "macos"))
            .then(|| std::env::vars_os().map(|(key, _)| key)),
    );
    if spec.isolated {
        cmd.arg(format!("{MARKER}={marker}"));
    }
    if lock.is_some() || spec.isolated || kimi {
        cmd.arg(&spec.program);
    }
    cmd.args(&spec.args).current_dir(&spec.cwd);
    cmd.env(MARKER, marker);
    let (stdin, piped) = match lock {
        Some(l) => match l.input(&spec.input) {
            Ok(f) => (Stdio::from(f), false),
            Err(e) => {
                return not_started(Ended::SpawnFailed(format!(
                    "writing the input into {}: {e}",
                    l.path().display()
                )));
            }
        },

        None => (Stdio::piped(), true),
    };
    let cap = CapSpec::new(limits.mem_bytes).with_kill_after(limits.kill_grace);
    let mut c = CapCommand::new(cap, &cmd)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .new_session();
    if let Some(m) = limits.method {
        c = c.method(m);
    }
    if c.get_method() == Method::Scope {
        // A slice of its own, which the caps the agent runs join (`HGL_AI_SLICE`).
        c = c.slice(turn_slice(marker)).slice_cpus(limits.cpus);
    }
    let mut tree = TreeId {
        turn_root: None,
        cgroup: None,
        lock: lock.and_then(TurnLock::listing_file),
        lock_path: lock.map(|l| l.path().to_path_buf()),
        marker: Some(marker.to_string()),
        pgid: None,
    };
    publish(slot, &tree);
    if Instant::now() >= limits.deadline {
        return not_started(Ended::TimedOut);
    }
    let mut child = match c.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("{}: {e}", spec.program.display());
            // The program was found, so `ENOENT` with the directory present is its
            // interpreter (or the cap's `systemd-run`) missing.
            let never = e.raw_os_error() == Some(libc::E2BIG)
                || (e.kind() == std::io::ErrorKind::NotFound && spec.cwd.is_dir());
            return not_started(if never {
                Ended::CannotStart(msg)
            } else {
                Ended::SpawnFailed(msg)
            });
        }
    };
    if piped && let Some(mut w) = child.take_stdin() {
        let input = spec.input.clone();
        // Ends with the command at the latest (`EPIPE`), if it never reads its stdin.
        tokio::task::spawn_blocking(move || {
            let _ = w.write_all(&input);
        });
    }
    let root = child.id();
    let scoped = child.method() == Method::Scope;
    if lock.is_some() {
        tree.turn_root = children::Root::capture(root);
    }
    let slice = child.slice().map(str::to_string);
    tree.pgid = child.pgid().and_then(|g| i32::try_from(g).ok());
    publish(slot, &tree);
    let stopper = child.stopper();
    let mut guard = Guard {
        stopper: Some(stopper.clone()),
        tree: tree.clone(),
    };
    let stderr_masker = masker.clone();
    let stdout = child.take_stdout().expect("piped");
    let stderr = child.take_stderr().expect("piped");
    let (ltx, mut lrx) = mpsc::channel::<Line>(64);
    let max = limits.max_line;
    let _reader = tokio::task::spawn_blocking(move || read_lines(stdout, max, ltx));
    let err_task = tokio::task::spawn_blocking(move || read_tail(stderr, err_log, &stderr_masker));
    let mut waiter = tokio::task::spawn_blocking(move || {
        child.wait_with_deadline(|_| Instant::now() >= limits.deadline)
    });

    let mut grace: Option<Instant> = None;
    let mut reason: Option<Ended> = None;
    let mut out_open = true;
    let mut stop_open = true;
    let mut long_lines = 0;
    let mut cg_tick = tokio::time::interval(Duration::from_millis(100));
    let mut on = |l: Line| match l {
        Line::Text(l) => {
            let l = masker.line(&l);
            if let Some(f) = out_log.as_mut() {
                let _ = writeln!(f, "{l}");
            }
            on_line(&l);
        }
        Line::TooLong(n) => {
            long_lines += 1;
            tracing::warn!(
                bytes = n,
                max = limits.max_line,
                "skipped an over-long line of agent output"
            );
        }
    };
    let waited = loop {
        tokio::select! {
            l = lrx.recv(), if out_open => match l {
                Some(l) => on(l),
                None => out_open = false,
            },
            r = &mut waiter => break r,
            _ = tokio::time::sleep_until(grace.unwrap_or_else(Instant::now)), if grace.is_some() && reason.is_none() => {
                reason = Some(Ended::ShutdownKilled);
                stopper.stop();
            }
            r = stop.changed(), if stop_open => {
                if r.is_err() {
                    stop_open = false;
                    continue;
                }
                let s = stop.borrow_and_update().clone();
                match s {
                    Stop::Now if reason.is_none() => {
                        reason = Some(Ended::Stopped);
                        stopper.stop();
                    }
                    Stop::SoftLimitEnd(why) if reason.is_none() => {
                        reason = Some(Ended::ControllerEnded(why));
                        stopper.stop();
                    }
                    Stop::Graceful(g) if grace.is_none() => grace = Some(Instant::now() + g),
                    _ => {}
                }
            }
            _ = cg_tick.tick(), if scoped && tree.cgroup.is_none() => {
                if let Some(cg) = scope_cgroup(root) {
                    let in_slice = slice.as_deref().and_then(|s| {
                        let p = cg.parent()?;
                        (p.file_name()? == s).then(|| p.to_path_buf())
                    });
                    tree.cgroup = Some(in_slice.unwrap_or(cg));
                    publish(slot, &tree);
                    guard.tree = tree.clone();
                }
            }
        }
    };
    tree.turn_root = None;
    publish(slot, &tree);
    // The rest of stdout; a helper still holding the pipe cannot hold the turn.
    let _ = tokio::time::timeout(DRAIN, async {
        while out_open {
            match lrx.recv().await {
                Some(l) => on(l),
                None => out_open = false,
            }
        }
    })
    .await;
    drop(lrx);
    let reaped = reap(&tree, limits.kill_grace, REAP_WAIT).await;
    if reaped {
        guard.disarm();
    }
    let stderr_tail = match tokio::time::timeout(DRAIN, err_task).await {
        Ok(Ok(s)) => s,
        _ => String::new(),
    };
    let ended = match waited {
        Ok(Ok(o)) => match reason {
            Some(r) if o.stopped => r,
            Some(r @ (Ended::Stopped | Ended::ShutdownKilled)) if !o.limit_reached() => r,
            _ if o.memory_limit => Ended::MemoryCap,
            _ if o.time_limit => Ended::TimedOut,
            _ if !o.started => Ended::SpawnFailed(format!(
                "the cap did not start the command (status {})",
                o.status
            )),
            _ => Ended::Exited(o.command_status),
        },
        Ok(Err(e)) => Ended::SpawnFailed(format!("waiting: {e}")),
        Err(e) => Ended::SpawnFailed(format!("waiting: {e}")),
    };
    Run {
        ended,
        stderr_tail,
        long_lines,
        reaped,
    }
}

fn not_started(ended: Ended) -> Run {
    Run {
        ended,
        stderr_tail: String::new(),
        long_lines: 0,
        reaped: true,
    }
}

/// Why `spec.program` cannot run: no such executable (on `PATH` for a bare name; a path
/// is taken from the command's directory). `None` when it is there, or `PATH` is unset.
pub fn missing_program(spec: &CmdSpec) -> Option<String> {
    let p = &spec.program;
    let bare = p.parent().is_none_or(|d| d.as_os_str().is_empty());
    let found = if bare {
        let path = spec
            .env
            .iter()
            .rev()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var_os("PATH"))?;
        std::env::split_paths(&path).any(|d| executable(&d.join(p)))
    } else {
        executable(&spec.cwd.join(p))
    };
    (!found).then(|| {
        let on = if bare { " on PATH" } else { "" };
        format!("{}: no such executable{on}", p.display())
    })
}

/// Why `program` cannot start as a turn's runtime here (see [`missing_program`]), checked
/// on the `PATH` a turn gets (hgl-ai#713).
pub fn missing_runtime(program: &std::path::Path) -> Option<String> {
    missing_program(&CmdSpec {
        program: program.to_path_buf(),
        args: Vec::new(),
        env: super::adapter::turn_path()
            .map(|path| vec![("PATH".into(), path)])
            .unwrap_or_default(),
        isolated: false,
        cwd: PathBuf::new(),
        input: Vec::new(),
    })
}

#[cfg(unix)]
pub(crate) fn executable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
pub(crate) fn executable(p: &std::path::Path) -> bool {
    p.is_file()
}

fn publish(slot: Option<&TreeSlot>, t: &TreeId) {
    if let Some(s) = slot {
        *s.lock().unwrap_or_else(|e| e.into_inner()) = Some(t.clone());
    }
}

/// Ends the tree if [`run`] is dropped or unwinds before reaping it.
struct Guard {
    stopper: Option<Stopper>,
    tree: TreeId,
}

impl Guard {
    fn disarm(&mut self) {
        self.stopper = None;
        self.tree = TreeId::default();
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(s) = &self.stopper {
            s.stop();
        }
        imp::signal(&self.tree, libc::SIGKILL);
    }
}

#[derive(Default)]
struct Listing {
    pids: Vec<i32>,
    // An unproven flock can block completion but cannot authorize a signal.
    inconclusive: bool,
}

impl Listing {
    #[cfg(any(target_os = "linux", test))]
    fn confirmed(&mut self, proof: FlockProof) -> bool {
        self.inconclusive |= proof == FlockProof::Inconclusive;
        proof == FlockProof::Held
    }

    fn gone(&self) -> bool {
        self.pids.is_empty() && !self.inconclusive
    }
}

/// SIGTERM what is left of the tree, wait up to `grace`, SIGKILL, wait up to `wait`.
/// `true` when nothing of it is left.
pub async fn reap(t: &TreeId, grace: Duration, wait: Duration) -> bool {
    #[cfg(target_os = "linux")]
    let initial = imp::listing(t);
    #[cfg(not(target_os = "linux"))]
    let initial = ps::initial(t, Instant::now() + grace).await;
    if initial.pids.is_empty() {
        return initial.gone();
    }
    imp::signal(t, libc::SIGTERM);
    if gone_within(t, grace).await {
        return true;
    }
    imp::signal(t, libc::SIGKILL);
    if gone_within(t, wait).await {
        return true;
    }
    tracing::error!(left = ?members(t), "could not verify turn cleanup after SIGKILL");
    false
}

async fn gone_within(t: &TreeId, d: Duration) -> bool {
    let end = Instant::now() + d;
    loop {
        if imp::listing(t).gone() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Live (non-zombie) processes of the tree, never this process.
pub fn members(t: &TreeId) -> Vec<i32> {
    imp::listing(t).pids
}

/// The scope cgroup the cap moved `pid` into, once it has.
fn scope_cgroup(pid: u32) -> Option<PathBuf> {
    let of = |p: &str| {
        let text = std::fs::read_to_string(format!("/proc/{p}/cgroup")).ok()?;
        text.lines()
            .find_map(|l| l.strip_prefix("0::"))
            .map(str::to_string)
    };
    let theirs = of(&pid.to_string())?;
    (theirs.ends_with(".scope") && Some(&theirs) != of("self").as_ref())
        .then(|| PathBuf::from(format!("/sys/fs/cgroup{theirs}")))
}

/// The processes of a cgroup and of every cgroup under it (a slice holds none itself).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn cgroup_procs(dir: &std::path::Path) -> Vec<i32> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(text) = std::fs::read_to_string(d.join("cgroup.procs")) {
            out.extend(text.lines().filter_map(|l| l.trim().parse::<i32>().ok()));
        }
        if let Ok(rd) = std::fs::read_dir(&d) {
            stack.extend(
                rd.flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.path()),
            );
        }
    }
    out
}

/// Send `sig` to the turn's process group, if it has one.
fn signal_group(t: &TreeId, sig: libc::c_int) {
    if let Some(g) = t.pgid.filter(|g| *g > 1) {
        // SAFETY: killpg(2) only sends a signal.
        unsafe {
            libc::killpg(g, sig);
        }
    }
}

/// Processes found through the process table ([`hgl_ai_cap::procs`]: libproc on macOS,
/// never `ps`, which a Seatbelt profile cannot run) and `lsof`: what a system without
/// `/proc` offers. Built everywhere (and tested on Linux); used where there is no `/proc`.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) mod ps {
    use super::{Instant, Listing, TreeId};
    use hgl_ai_cap::procs;
    use std::collections::BTreeSet;
    use std::io::Read as _;
    use std::path::Path;
    use std::process::{Command, Stdio};

    /// Bound on a listing read.
    const LIST: u64 = 16 << 20;

    fn listing(cmd: &mut Command) -> std::io::Result<String> {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child = child?;
        let mut buf = Vec::new();
        let read = child
            .stdout
            .take()
            .unwrap()
            .take(LIST + 1)
            .read_to_end(&mut buf);
        if read.is_err() || buf.len() as u64 > LIST {
            let _ = child.kill();
        }
        let status = child.wait()?;
        read?;
        if !status.success() || buf.len() as u64 > LIST {
            return Err(std::io::Error::other("incomplete lock holder listing"));
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    /// `(pid, pgid, zombie)` of every process visible here.
    pub fn table() -> Vec<(i32, i32, bool)> {
        procs::list()
            .into_iter()
            .filter_map(|p| {
                Some((
                    i32::try_from(p.pid).ok()?,
                    i32::try_from(p.pgid).ok()?,
                    p.zombie,
                ))
            })
            .collect()
    }

    /// Whether `pid` is a zombie (or gone).
    #[cfg(any(test, feature = "test-util"))]
    pub fn zombie(pid: i32) -> bool {
        u32::try_from(pid)
            .ok()
            .and_then(procs::get)
            .is_none_or(|p| p.zombie)
    }

    // Read parent and PID together. Looking up the parent later would let a
    // vanished holder or a reused PID masquerade as a fork of the bridge.
    type Holder = (i32, i32);

    fn lsof_listing(
        macos: bool,
        mut run: impl FnMut(&str) -> std::io::Result<String>,
    ) -> std::io::Result<Vec<Holder>> {
        let output = if macos {
            run("/usr/sbin/lsof").or_else(|_| run("lsof"))
        } else {
            run("lsof")
        }?;
        let invalid = || std::io::Error::other("invalid lsof holder");
        let mut fields = output.lines().peekable();
        let mut holders = Vec::new();
        while let Some(line) = fields.next() {
            let pid: i32 = line
                .strip_prefix('p')
                .ok_or_else(invalid)?
                .parse()
                .map_err(|_| invalid())?;
            let parent: i32 = fields
                .next()
                .and_then(|s| s.strip_prefix('R'))
                .ok_or_else(invalid)?
                .parse()
                .map_err(|_| invalid())?;
            if pid <= 0 || parent < 0 || !fields.next().is_some_and(|s| s.starts_with('f')) {
                return Err(invalid());
            }
            while fields.next_if(|s| s.starts_with('f')).is_some() {}
            holders.push((pid, parent));
        }
        Ok(holders)
    }

    fn matches_lock(t: &TreeId, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        path.symlink_metadata()
            .is_ok_and(|m| m.is_file() && Some((m.dev(), m.ino())) == t.lock_id())
    }

    /// A path-based listing is evidence only while it names the held descriptor.
    fn verified_holders(
        t: &TreeId,
        list: impl FnOnce(&Path) -> std::io::Result<Vec<Holder>>,
    ) -> Option<Vec<Holder>> {
        let path = t.lock_path.as_deref()?;
        if !matches_lock(t, path) {
            return None;
        }
        let holders = list(path).ok()?;
        matches_lock(t, path).then_some(holders)
    }

    fn checked_listing(
        t: &TreeId,
        table: &[(i32, i32, bool)],
        list: impl FnOnce(&Path) -> std::io::Result<Vec<Holder>>,
    ) -> (Listing, Vec<i32>) {
        let me = std::process::id() as i32;
        let mut out = BTreeSet::new();
        // Failed checks cannot authorize a signal. Verified group members still count.
        let holders = if t.lock_path.is_some() || t.lock.is_some() {
            verified_holders(t, list)
        } else {
            Some(Vec::new())
        };
        let mut pending: BTreeSet<_> = holders
            .iter()
            .flatten()
            .map(|&(pid, _)| pid)
            .filter(|p| *p != me && *p > 1)
            .collect();
        for &(pid, pgid, zombie) in table {
            // lsof runs after this snapshot. A zombie's PID may have been
            // reused by a new holder, so leave that holder pending.
            if zombie {
                continue;
            }
            let holder = pending.remove(&pid);
            if pid != me && pid > 1 && (holder || t.pgid == Some(pgid)) {
                out.insert(pid);
            }
        }
        let result = Listing {
            pids: out.into_iter().collect(),
            inconclusive: holders.is_none() || !pending.is_empty(),
        };
        // Only direct bridge children absent from the first snapshot can
        // be concurrent forks. A turn descendant could hand off the fd.
        let forks = if result.pids.is_empty()
            && !pending.is_empty()
            && table.iter().any(|&(pid, _, zombie)| pid == me && !zombie)
            && !table.iter().any(|(pid, _, _)| pending.contains(pid))
            && holders.as_ref().is_some_and(|seen| {
                seen.iter().any(|&(pid, _)| pid == me)
                    && seen.iter().all(|&(pid, parent)| pid == me || parent == me)
            }) {
            pending.into_iter().collect()
        } else {
            Vec::new()
        };
        (result, forks)
    }

    // A PID missing from a snapshot alone could be a partial enumeration.
    fn exited(pid: i32) -> bool {
        // SAFETY: signal zero checks the existence of a positive PID.
        unsafe {
            libc::kill(pid, 0) == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }
    }

    /// Confirmation is only for the initial, target-free reap. Grace and
    /// kill waits already rescan. Signals and member queries never confirm.
    async fn confirm(
        t: &TreeId,
        forks: &[i32],
        deadline: Instant,
        gone: impl Fn(i32) -> bool,
        snapshot: impl FnOnce() -> Vec<(i32, i32, bool)> + Send + 'static,
        scan: impl Future<Output = bool>,
    ) -> bool {
        if forks.is_empty() || Instant::now() >= deadline {
            return false;
        }
        let me = std::process::id() as i32;
        // A running libproc scan cannot be interrupted. Leave only the
        // read-only snapshot on the blocking pool and discard late results.
        let mut refresh =
            tokio::task::spawn_blocking(move || (Instant::now() < deadline).then(snapshot));
        let Ok(Ok(Some(fresh))) = tokio::time::timeout_at(deadline, &mut refresh).await else {
            refresh.abort(); // Cancel if still queued.
            return false;
        };
        if Instant::now() >= deadline {
            return false;
        }
        if !fresh.iter().any(|&(pid, _, zombie)| pid == me && !zombie)
            || fresh.iter().any(|&(pid, pgid, zombie)| {
                forks.contains(&pid) || (pid != me && !zombie && t.pgid == Some(pgid))
            })
            || !forks.iter().copied().all(gone)
            || Instant::now() >= deadline
        {
            return false;
        }
        tokio::time::timeout_at(deadline, scan).await == Ok(true) && Instant::now() < deadline
    }

    // Keep the extra lsof cancellable, with output bounded to one bridge PID.
    async fn bridge_only(t: &TreeId, deadline: Instant) -> std::io::Result<bool> {
        use tokio::io::AsyncReadExt as _;
        let Some(path) = t.lock_path.as_deref().filter(|path| matches_lock(t, path)) else {
            return Ok(false);
        };
        if Instant::now() >= deadline {
            return Ok(false);
        }
        let mut child = tokio::process::Command::new("/usr/sbin/lsof")
            .arg("-t")
            .arg("--")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .take(32)
            .read_to_end(&mut bytes)
            .await?;
        Ok(bytes == format!("{}\n", std::process::id()).as_bytes()
            && child.wait().await?.success()
            && matches_lock(t, path))
    }

    pub(super) async fn initial(t: &TreeId, deadline: Instant) -> Listing {
        let (mut result, forks) = observe(t);
        if confirm(t, &forks, deadline, exited, table, async {
            bridge_only(t, deadline).await.unwrap_or(false)
        })
        .await
        {
            result.inconclusive = false;
        }
        result
    }

    pub(super) fn observe(t: &TreeId) -> (Listing, Vec<i32>) {
        let processes = if t.pgid.is_some() || t.lock_path.is_some() {
            table()
        } else {
            Vec::new()
        };
        checked_listing(t, &processes, holders)
    }

    #[cfg(test)]
    fn locked_tree(d: &Path) -> TreeId {
        let path = d.join("lock");
        TreeId {
            lock: Some(std::sync::Arc::new(std::fs::File::create(&path).unwrap())),
            lock_path: Some(path),
            pgid: Some(42),
            ..TreeId::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_fork_between_the_snapshot_and_lsof_needs_fresh_proof_of_absence() {
        let d = tempfile::tempdir().unwrap();
        let tree = locked_tree(d.path());
        let me = std::process::id() as i32;
        let child = me + 1;
        let bridge = (me, me, false);
        let deadline = Instant::now() + std::time::Duration::from_secs(1);
        let observe = |first: &[_], parent| {
            let (result, forks) =
                checked_listing(&tree, first, |_| Ok(vec![(me, 1), (child, parent)]));
            assert!(!result.gone());
            assert!(result.pids.is_empty());
            forks
        };
        assert!(observe(&[], me).is_empty());
        assert!(observe(&[bridge, (child, 43, true)], me).is_empty());
        let forks = observe(&[bridge], me);
        assert_eq!(forks, [child]);
        let check = |second, exited, alone| {
            confirm(
                &tree,
                &forks,
                deadline,
                move |_| exited,
                move || second,
                std::future::ready(alone),
            )
        };
        assert!(check(vec![bridge], true, true).await);
        assert!(!check(vec![bridge], true, false).await);
        assert!(!check(vec![bridge], false, true).await);
        assert!(!check(vec![], true, true).await);
        assert!(!check(vec![bridge, (child, 43, false)], true, true).await);
        assert!(!check(vec![bridge, (me + 2, 42, false)], true, true).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_holder_handoff_cannot_be_cleared_by_a_bridge_only_scan() {
        let d = tempfile::tempdir().unwrap();
        let tree = locked_tree(d.path());
        let me = std::process::id() as i32;
        let holder = me + 1;
        let bridge = (me, me, false);
        // A turn descendant outside the group can fork after the next lsof
        // enumerates PIDs and close its fd before its descriptors are read.
        let (listing, forks) = checked_listing(&tree, &[bridge], |_| {
            lsof_listing(true, |_| {
                Ok(format!("p{me}\nR1\nf4\np{holder}\nR{}\nf9\n", me + 2))
            })
        });
        assert!(listing.pids.is_empty() && !listing.gone());
        assert!(forks.is_empty());
        let deadline = Instant::now() + std::time::Duration::from_secs(1);
        // Even if the original holder has since exited, its child may write.
        assert!(
            !confirm(
                &tree,
                &forks,
                deadline,
                |_| true,
                move || vec![bridge],
                async { true }
            )
            .await
        );
    }

    #[tokio::test(start_paused = true)]
    async fn confirmation_expires_while_the_process_table_is_still_refreshing() {
        use tokio::sync::oneshot;
        let d = tempfile::tempdir().unwrap();
        let tree = locked_tree(d.path());
        let me = std::process::id() as i32;
        let forks = [me + 1];
        let (started, refreshing) = oneshot::channel();
        let (release, blocked) = oneshot::channel();
        let budget = std::time::Duration::from_millis(50);
        let confirmation = confirm(
            &tree,
            &forks,
            Instant::now() + budget,
            |_| panic!("late exit probe"),
            move || {
                started.send(()).unwrap();
                let _ = blocked.blocking_recv();
                vec![(me, me, false)]
            },
            async { panic!("late holder scan") },
        );
        let (confirmed, ()) = tokio::join!(confirmation, async {
            refreshing.await.unwrap();
            tokio::time::advance(budget * 2).await;
        });
        assert!(!confirmed);
        release.send(()).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_reap_cannot_start_a_confirmation() {
        use std::time::Duration;
        let d = tempfile::tempdir().unwrap();
        let tree = locked_tree(d.path());
        let me = std::process::id() as i32;
        let snapshot = move || vec![(me, me, false)];
        let budget = Duration::from_millis(50);
        let deadline = Instant::now() + budget;
        let mut scans = 0;
        let (result, forks) = checked_listing(&tree, &snapshot(), |_| {
            scans += 1;
            Ok(vec![(me, 1), (me + 1, me)])
        });
        assert!(!result.gone());
        assert_eq!(forks, [me + 1]);
        tokio::time::advance(budget).await;
        let late = confirm(
            &tree,
            &forks,
            deadline,
            |_| true,
            || panic!("late snapshot"),
            async {
                scans += 1;
                true
            },
        )
        .await;
        assert!(!late);
        assert_eq!(scans, 1);

        let deadline = Instant::now() + budget;
        let (started, scanning) = tokio::sync::oneshot::channel();
        let slow = confirm(&tree, &forks, deadline, |_| true, snapshot, async {
            started.send(()).unwrap();
            std::future::pending().await
        });
        let (result, ()) = tokio::join!(slow, async {
            scanning.await.unwrap();
            tokio::time::advance(budget).await;
        });
        assert!(!result);
    }

    #[test]
    fn only_verified_absence_allows_turn_completion() {
        fn turn_listing(
            tree: &TreeId,
            table: &[(i32, i32, bool)],
            list: impl FnOnce(&Path) -> std::io::Result<Vec<i32>>,
        ) -> Listing {
            checked_listing(tree, table, |path| {
                list(path).map(|pids| pids.into_iter().map(|pid| (pid, 0)).collect())
            })
            .0
        }

        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("lock");
        let file = std::fs::File::create(&path).unwrap();
        let tree = TreeId {
            lock: Some(std::sync::Arc::new(file)),
            lock_path: Some(path),
            ..TreeId::default()
        };
        let me = std::process::id() as i32;
        let pid = me + 1;
        let table = [(pid, pid, false)];
        let unverified = |listing: Listing| {
            assert!(listing.pids.is_empty(), "no unverified signal targets");
            assert!(!listing.gone(), "no commit or push without proof of exit");
        };
        assert!(turn_listing(&tree, &table, |_| Ok(vec![])).gone());
        assert!(turn_listing(&tree, &table, |_| Ok(vec![me])).gone());
        let missing = TreeId {
            lock: None,
            ..tree.clone()
        };
        unverified(turn_listing(&missing, &table, |_| panic!("no descriptor")));
        let held = turn_listing(&tree, &table, |_| Ok(vec![pid]));
        assert_eq!(held.pids, [pid]);
        assert!(!held.gone());
        unverified(turn_listing(&tree, &[], |_| Ok(vec![pid])));
        unverified(
            checked_listing(&tree, &table, |_| {
                lsof_listing(true, |_| Err(std::io::Error::other("incomplete listing")))
            })
            .0,
        );
        let group = TreeId {
            pgid: Some(pid),
            ..tree.clone()
        };
        let stale = [(pid, pid, true)];
        assert!(turn_listing(&group, &stale, |_| Ok(vec![])).gone());
        unverified(turn_listing(&group, &stale, |_| Ok(vec![pid])));
        let mixed = [stale[0], (pid + 1, pid, false)];
        let conflict = turn_listing(&group, &mixed, |_| Ok(vec![pid]));
        assert_eq!(conflict.pids, [pid + 1]);
        assert!(conflict.inconclusive);
        let partial = turn_listing(&group, &table, |_| Err(std::io::ErrorKind::NotFound.into()));
        assert_eq!(partial.pids, [pid]);
        assert!(partial.inconclusive);
        unverified(turn_listing(&tree, &table, |p| {
            std::fs::remove_file(p).unwrap();
            std::fs::File::create(p).unwrap();
            Ok(vec![pid])
        }));
        unverified(turn_listing(&tree, &table, |_| panic!("wrong file")));
    }

    /// The processes that have `path` open.
    pub fn holders(path: &Path) -> std::io::Result<Vec<Holder>> {
        lsof_listing(cfg!(target_os = "macos"), |program| {
            listing(Command::new(program).arg("-FpRf").arg("--").arg(path))
        })
    }

    #[cfg(test)]
    #[test]
    fn lsof_selection_and_fallback() {
        let mut calls = Vec::new();
        let out = lsof_listing(true, |program| {
            calls.push(program.to_owned());
            if program.starts_with('/') {
                Err(std::io::ErrorKind::NotFound.into())
            } else {
                Ok("p42\nR5\nf8\nf9\n".into())
            }
        });
        assert_eq!(out.unwrap(), [(42, 5)]);
        assert_eq!(calls, ["/usr/sbin/lsof", "lsof"]);
        calls.clear();
        assert_eq!(
            lsof_listing(true, |p| {
                calls.push(p.to_owned());
                Ok(String::new())
            })
            .unwrap(),
            Vec::<Holder>::new()
        );
        assert_eq!(calls, ["/usr/sbin/lsof"]);
        calls.clear();
        assert!(
            lsof_listing(false, |p| {
                calls.push(p.to_owned());
                Err(std::io::ErrorKind::NotFound.into())
            })
            .is_err()
        );
        assert_eq!(calls, ["lsof"]);
        for bad in [
            "42\ninvalid\n",
            "p42\nf9\n",
            "p42\nR2\n",
            "p42\nR2\nf9\ninvalid\n",
        ] {
            assert!(lsof_listing(true, |_| Ok(bad.into())).is_err());
        }
    }
}

/// The device and inode in this record belong to the same open file
/// description as the flock. A bind mount can have a different mount ID.
#[cfg(any(target_os = "linux", test))]
fn exclusive_flock(info: &str) -> Option<&str> {
    info.lines()
        .filter_map(|line| line.strip_prefix("lock:"))
        .find_map(|lock| {
            let mut fields = lock.split_ascii_whitespace();
            if fields.nth(1) == Some("FLOCK")
                && fields.next() == Some("ADVISORY")
                && fields.next() == Some("WRITE")
            {
                fields.nth(1) // skip the original locker's pid
            } else {
                None
            }
        })
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlockProof {
    Absent,
    Inconclusive,
    Held,
}

#[cfg(any(target_os = "linux", test))]
fn verified_turn_flock(
    lock: (u64, u64),
    direct_id: Option<&str>,
    stat: impl Fn() -> Option<(u64, u64)>,
    read: impl FnOnce() -> std::io::Result<String>,
    pin: impl FnOnce() -> Option<((u64, u64), String)>,
) -> FlockProof {
    if stat() != Some(lock) {
        return FlockProof::Absent;
    }
    let Ok(info) = read() else {
        return FlockProof::Inconclusive;
    };
    let Some(record) = exclusive_flock(&info) else {
        return FlockProof::Absent;
    };
    if stat() != Some(lock) {
        return FlockProof::Inconclusive;
    }
    // Two stats cannot exclude an fd swapped away and back. On OverlayFS
    // even an equal flock record requires the pinned description.
    if Some(record) == direct_id
        || pin().is_some_and(|(id, local)| id == lock && exclusive_flock(&local) == Some(record))
    {
        FlockProof::Held
    } else {
        FlockProof::Inconclusive
    }
}

#[test]
fn only_an_exclusive_flock_on_the_expected_file_counts() {
    use FlockProof::{Absent, Held, Inconclusive};
    let lock = (7, 42);
    let fd = std::cell::Cell::new(lock);
    let stat = || Some(fd.get());
    let info = "mnt_id:\t18\nino:\t42\nlock:\t1: FLOCK  ADVISORY  WRITE 123 00:07:42 0 EOF\n";
    let check = |s: &str, pinned| {
        verified_turn_flock(lock, Some("00:07:42"), stat, || Ok(s.into()), || pinned)
    };
    assert_eq!(check(info, None), Held);
    assert_eq!(check("ino:\t42\n", None), Absent);
    assert_eq!(check(&info.replace("FLOCK", "POSIX"), None), Absent);
    assert_eq!(check(&info.replace("WRITE", "READ"), None), Absent);
    assert_eq!(check(&info.replace("07:42", "07:43"), None), Inconclusive);

    // Both remote stats see the unlocked original. The intervening read
    // sees a flock on a different layer with the same inode number.
    let overlay = info.replace("00:07", "00:ab");
    assert_eq!(check(&overlay, None), Inconclusive);
    assert_eq!(
        check(&overlay, Some(((8, 42), overlay.clone()))),
        Inconclusive
    );
    assert_eq!(
        check(&overlay, Some((lock, "ino:\t42\n".into()))),
        Inconclusive
    );
    assert_eq!(check(&overlay, Some((lock, info.into()))), Inconclusive);
    assert_eq!(check(&overlay, Some((lock, overlay.clone()))), Held);

    // With xino overflow another layer can even produce the same record.
    // Both stats still see the original descriptor after a swap and restore.
    let equal_record =
        |pinned| verified_turn_flock(lock, None, stat, || Ok(info.into()), || pinned);
    let mut listing = Listing::default();
    assert!(listing.gone());
    assert!(
        !listing.confirmed(equal_record(None)),
        "no signal without proof"
    );
    assert!(!listing.gone(), "no commit or push without proof of exit");
    assert_eq!(equal_record(Some(((8, 42), info.into()))), Inconclusive);
    assert_eq!(
        equal_record(Some((lock, "ino:\t42\n".into()))),
        Inconclusive
    );
    assert_eq!(equal_record(Some((lock, info.into()))), Held);
    assert_eq!(
        verified_turn_flock(
            lock,
            Some("00:07:42"),
            stat,
            || {
                fd.set((8, 42));
                Ok(info.into())
            },
            || None
        ),
        Inconclusive
    );
    assert_eq!(
        verified_turn_flock(
            lock,
            Some("00:07:42"),
            stat,
            || panic!("wrong file"),
            || None
        ),
        Absent
    );
}

#[cfg(any(test, all(target_os = "linux", feature = "test-util")))]
#[doc(hidden)]
#[derive(Debug, PartialEq, Eq)]
pub enum ChildProof {
    Direct,
    Pinned,
    MissingPin,
}

/// Btrfs can report a different device in the flock record than in stat.
#[cfg(any(test, all(target_os = "linux", feature = "test-util")))]
fn child_proof(direct: Option<&str>, info: &str, pin: impl FnOnce() -> bool) -> ChildProof {
    let record = exclusive_flock(info).expect("child's inherited exclusive flock");
    if direct == Some(record) {
        ChildProof::Direct
    } else if pin() {
        ChildProof::Pinned
    } else {
        ChildProof::MissingPin
    }
}

#[test]
fn a_subvolume_device_mismatch_requires_a_pin() {
    let info = "lock:\t1: FLOCK  ADVISORY  WRITE 123 00:ab:42 0 EOF\n";
    assert_eq!(
        child_proof(Some("00:ab:42"), info, || panic!("direct match")),
        ChildProof::Direct
    );
    for direct in [Some("00:07:42"), None] {
        assert_eq!(child_proof(direct, info, || false), ChildProof::MissingPin);
        assert_eq!(child_proof(direct, info, || true), ChildProof::Pinned);
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{FlockProof, Listing, MARKER, TreeId, cgroup_procs, signal_group};
    use std::collections::BTreeSet;
    use std::io::Read as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::fs::MetadataExt;

    /// Only allow a direct record match after ruling out OverlayFS on
    /// the bridge's open lock. An unknown filesystem requires pinning too.
    fn direct_flock_id(file: &std::fs::File, dev: u64, ino: u64) -> Option<String> {
        let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: file stays open and fs has space for one statfs result.
        if unsafe { libc::fstatfs(file.as_raw_fd(), fs.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: fstatfs initialized the result on success.
        let fs = unsafe { fs.assume_init() };
        if fs.f_type as u32 == libc::OVERLAYFS_SUPER_MAGIC as u32 {
            return None;
        }
        Some(format!(
            "{:02x}:{:02x}:{ino}",
            libc::major(dev),
            libc::minor(dev)
        ))
    }

    pub(super) fn listing(t: &TreeId) -> Listing {
        if t.cgroup.is_none() && t.lock.is_none() && t.marker.is_none() && t.pgid.is_none() {
            return Listing::default();
        }
        let me = std::process::id() as i32;
        let lock_id = t.lock_id().map(|(dev, ino)| {
            let direct = t
                .lock
                .as_deref()
                .and_then(|file| direct_flock_id(file, dev, ino));
            ((dev, ino), direct)
        });
        let my_exe = std::fs::read_link("/proc/self/exe").ok();
        let mut out = BTreeSet::new();
        if let Some(cg) = &t.cgroup {
            out.extend(cgroup_procs(cg));
        }
        let marker = t
            .marker
            .as_ref()
            .map(|m| format!("{MARKER}={m}").into_bytes());
        let mut result = Listing {
            inconclusive: t.lock.is_some() && lock_id.is_none(),
            ..Listing::default()
        };
        if let Ok(rd) = std::fs::read_dir("/proc") {
            for e in rd.flatten() {
                let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
                    continue;
                };
                if pid == me || out.contains(&pid) {
                    continue;
                }
                let Some((_, ppid, pgrp)) = stat(pid) else {
                    continue;
                };
                // A child of this process between fork and exec holds a copy of every
                // descriptor and this process's environment; it is not of the turn.
                let forking = ppid == me
                    && my_exe.is_some()
                    && std::fs::read_link(format!("/proc/{pid}/exe")).ok() == my_exe;
                if forking {
                    continue;
                }
                if t.pgid.is_some_and(|g| g == pgrp)
                    || lock_id.as_ref().is_some_and(|(lock, direct)| {
                        result.confirmed(holds(pid, *lock, direct.as_deref()))
                    })
                    || marker.as_ref().is_some_and(|m| has_env(pid, m))
                {
                    out.insert(pid);
                }
            }
        } else {
            result.inconclusive = true;
        }
        result.pids = out
            .into_iter()
            .filter(|p| {
                *p != me && *p > 1 && stat(*p).is_some_and(|(s, _, _)| s != 'Z' && s != 'X')
            })
            .collect();
        result
    }

    /// `(state, ppid, pgrp)`.
    fn stat(pid: i32) -> Option<(char, i32, i32)> {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // `pid (comm) state ppid pgrp ...`; comm may hold spaces and parens.
        let rest = &s[s.rfind(')')? + 1..];
        let mut f = rest.split_whitespace();
        let state = f.next()?.chars().next()?;
        let ppid = f.next()?.parse().ok()?;
        let pgrp = f.next()?.parse().ok()?;
        Some((state, ppid, pgrp))
    }

    /// A private duplicate keeps stat and fdinfo on one description even
    /// if the other process reuses its fd. A denied copy proves nothing.
    fn pinned_flock(pid: i32, fd: i32) -> Option<((u64, u64), String)> {
        // SAFETY: pidfd_open takes a numeric pid and flags.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if raw < 0 {
            return None;
        }
        // SAFETY: the successful call returned a new owned pidfd.
        let process = unsafe { OwnedFd::from_raw_fd(raw as i32) };
        // SAFETY: process is live here and the remaining arguments are integers.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_getfd, process.as_raw_fd(), fd, 0) };
        if raw < 0 {
            return None;
        }
        // SAFETY: pidfd_getfd returned a new owned duplicate.
        let file = unsafe { std::fs::File::from_raw_fd(raw as i32) };
        let meta = file.metadata().ok()?;
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{raw}")).ok()?;
        Some(((meta.dev(), meta.ino()), info))
    }

    #[cfg(feature = "test-util")]
    pub fn child_flock_proof(file: &std::fs::File, pid: i32, fd: i32) -> super::ChildProof {
        let meta = file.metadata().unwrap();
        let direct = direct_flock_id(file, meta.dev(), meta.ino());
        let info = std::fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}")).unwrap();
        super::child_proof(direct.as_deref(), &info, || pinned_flock(pid, fd).is_some())
    }

    fn holds(pid: i32, lock: (u64, u64), direct_id: Option<&str>) -> FlockProof {
        let Ok(rd) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            return FlockProof::Absent;
        };
        let mut proof = FlockProof::Absent;
        for e in rd.flatten() {
            match super::verified_turn_flock(
                lock,
                direct_id,
                || std::fs::metadata(e.path()).ok().map(|m| (m.dev(), m.ino())),
                || {
                    let path =
                        std::path::PathBuf::from(format!("/proc/{pid}/fdinfo")).join(e.file_name());
                    std::fs::read_to_string(path)
                },
                || pinned_flock(pid, e.file_name().to_str()?.parse().ok()?),
            ) {
                FlockProof::Held => return FlockProof::Held,
                FlockProof::Inconclusive => proof = FlockProof::Inconclusive,
                FlockProof::Absent => {}
            }
        }
        proof
    }

    fn has_env(pid: i32, needle: &[u8]) -> bool {
        let Ok(f) = std::fs::File::open(format!("/proc/{pid}/environ")) else {
            return false;
        };
        let mut buf = Vec::new();
        if f.take(1 << 20).read_to_end(&mut buf).is_err() {
            return false;
        }
        buf.split(|b| *b == 0).any(|kv| kv == needle)
    }

    pub fn signal(t: &TreeId, sig: libc::c_int) {
        for pid in listing(t).pids {
            // SAFETY: kill(2) only sends a signal; no memory is shared.
            unsafe {
                libc::kill(pid, sig);
            }
        }
        signal_group(t, sig);
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    //! Without `/proc`: the turn's process group (libproc) and the turn lock's holders (`lsof`).
    use super::{Listing, TreeId, ps, signal_group};

    pub(super) fn listing(t: &TreeId) -> Listing {
        ps::observe(t).0
    }

    pub fn signal(t: &TreeId, sig: libc::c_int) {
        for pid in listing(t).pids {
            // SAFETY: kill(2) only sends a signal; no memory is shared.
            unsafe {
                libc::kill(pid, sig);
            }
        }
        signal_group(t, sig);
    }
}

/// Whether `pid` is a live process, not a zombie: what the tests check after a reap.
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 checks existence only.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    if cfg!(target_os = "linux") {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
            s.rfind(')')
                .and_then(|i| s[i + 1..].split_whitespace().next())
                .is_some_and(|st| st != "Z" && st != "X")
        })
    } else {
        !ps::zombie(pid)
    }
}

enum Line {
    Text(String),
    /// A line over the bound, skipped; its length.
    TooLong(usize),
}

/// Send stdout lines of at most `max` bytes; memory stays bounded whatever the agent
/// prints. Runs on a blocking thread until EOF or until the receiver is gone.
fn read_lines(r: impl Read, max: usize, tx: mpsc::Sender<Line>) {
    let mut r = BufReader::with_capacity(64 * 1024, r);
    let mut buf: Vec<u8> = Vec::new();
    let mut over: Option<usize> = None;
    loop {
        let avail = match r.fill_buf() {
            Ok(a) => a,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if avail.is_empty() {
            break;
        }
        let nl = avail.iter().position(|b| *b == b'\n');
        let n = nl.unwrap_or(avail.len());
        match &mut over {
            Some(skipped) => *skipped += n,
            None if buf.len() + n > max => {
                over = Some(buf.len() + n);
                buf = Vec::new();
            }
            None => buf.extend_from_slice(&avail[..n]),
        }
        r.consume(if nl.is_some() { n + 1 } else { n });
        if nl.is_some() {
            let line = match over.take() {
                Some(skipped) => Line::TooLong(skipped),
                None => Line::Text(String::from_utf8_lossy(&std::mem::take(&mut buf)).into_owned()),
            };
            if tx.blocking_send(line).is_err() {
                return;
            }
        }
    }
    let last = match over {
        Some(skipped) => Some(Line::TooLong(skipped)),
        None if !buf.is_empty() => Some(Line::Text(String::from_utf8_lossy(&buf).into_owned())),
        None => None,
    };
    if let Some(l) = last {
        let _ = tx.blocking_send(l);
    }
}

fn read_tail(mut r: impl Read, mut log: Option<std::fs::File>, masker: &Masker) -> String {
    let mut tail: Vec<u8> = Vec::new();
    let mut pending = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = match r.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => 0,
        };
        pending.extend_from_slice(&buf[..n]);
        let masked = masker.output(&mut pending, n == 0);
        if let Some(f) = log.as_mut() {
            let _ = f.write_all(&masked);
        }
        tail.extend_from_slice(&masked);
        if tail.len() > 2 * STDERR_TAIL {
            tail.drain(..tail.len() - STDERR_TAIL);
        }
        if n == 0 {
            break;
        }
    }
    if tail.len() > STDERR_TAIL {
        tail.drain(..tail.len() - STDERR_TAIL);
    }
    String::from_utf8_lossy(&tail).into_owned()
}

#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub mod testing;

#[cfg(all(target_os = "linux", feature = "test-util"))]
#[doc(hidden)]
pub use imp::child_flock_proof;

#[cfg(test)]
mod tests {
    use super::testing::*;

    #[test]
    fn unattended_settings_win_over_inherited_and_task_values() {
        let mut spec = sh("", std::path::Path::new("."));
        spec.env = unattended::ENV
            .iter()
            .map(|&(key, _)| (key.into(), "override".into()))
            .collect();
        for policy in [
            AgentEnv::Host,
            AgentEnv::Seat(Runtime::Codex),
            AgentEnv::Seat(Runtime::Kimi),
            AgentEnv::Provider,
            AgentEnv::Screen,
        ] {
            let mut cmd = unattended::command(&spec.program).unwrap();
            let inherited = spec.env.iter().map(|(key, _)| key.clone());
            configure_child_env(&mut cmd, policy, &spec, Some(inherited));
            let edits: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
            for &(key, value) in unattended::ENV {
                assert_eq!(
                    edits[std::ffi::OsStr::new(key)],
                    Some(value.as_ref()),
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn isolated_launch_restores_unattended_settings_after_env_reset() {
        let mut spec = sh("", std::path::Path::new("."));
        spec.isolated = true;
        spec.env.push(("GIT_ASKPASS".into(), "override".into()));
        let mut cmd = unattended::command("/usr/bin/env").unwrap();
        configure_child_env(&mut cmd, AgentEnv::Host, &spec, None::<std::iter::Empty<_>>);
        let mut args = cmd.get_args();
        assert_eq!(args.next(), Some("-i".as_ref()));
        let settings: std::collections::BTreeMap<_, _> = args
            .map(|arg| arg.to_str().unwrap().split_once('=').unwrap())
            .collect();
        for &(key, value) in unattended::ENV {
            assert_eq!(settings[key], value, "{key}");
        }
    }

    #[test]
    fn provider_policy_removes_native_credentials() {
        let spec = sh("", std::path::Path::new("."));
        let mut cmd = unattended::command(&spec.program).unwrap();
        let inherited = [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CONFIG_DIR",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
            "GH_TOKEN",
            "HGL_AI_CONFIG",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
            "CARGO_HOME",
        ];
        configure_child_env(
            &mut cmd,
            AgentEnv::Provider,
            &spec,
            Some(inherited.into_iter().map(OsString::from)),
        );
        let edits: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        for key in &inherited[..4] {
            assert_eq!(edits.get(std::ffi::OsStr::new(key)).copied(), Some(None));
        }
        assert!(!edits.contains_key(std::ffi::OsStr::new("GH_TOKEN")));
        if cfg!(target_os = "linux") {
            for key in &inherited[5..] {
                assert!(
                    !edits.contains_key(std::ffi::OsStr::new(key)),
                    "{key} must be inherited"
                );
            }
        }
    }

    #[test]
    fn stderr_masks_split_reads_before_log_and_tail() {
        struct Chunks(&'static [u8]);
        impl std::io::Read for Chunks {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.len().min(out.len()).min(3);
                out[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let mut masker = super::Masker::default();
        masker.add(b"secret-token");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stderr");
        let file = std::fs::File::create(&path).unwrap();
        let tail = super::read_tail(Chunks(b"before secret-token after"), Some(file), &masker);
        assert_eq!(tail, "before [redacted] after");
        assert_eq!(std::fs::read_to_string(path).unwrap(), tail);
    }

    #[test]
    fn literal_masker_handles_split_and_overlapping_secrets() {
        let mut m = super::Masker::default();
        m.add(b"secret-token");
        m.add(b"secret-t");
        let mut pending = Vec::new();
        let mut output = Vec::new();
        for chunk in [b"before sec".as_slice(), b"ret-", b"token and secret-t!"] {
            pending.extend_from_slice(chunk);
            output.extend(m.output(&mut pending, false));
        }
        output.extend(m.output(&mut pending, true));
        assert_eq!(output, b"before [redacted] and [redacted]!");
        assert_eq!(
            m.line(r#"{"token":"secret-token"}"#),
            r#"{"token":"[redacted]"}"#
        );
    }

    /// hgl-ai#1129: values under the secret minimum are never masked from any source —
    /// masking a flag like `CLAUDE_CODE_ATTRIBUTION_HEADER=0` would redact every `0` of
    /// a session id the bridge records. Real-length secrets still mask.
    #[test]
    fn short_values_are_never_masked() {
        let mut m = super::Masker::default();
        m.add(b"0");
        m.add(b"short7c");
        m.add(b"exactly8");
        let line = r#"{"type":"result","session_id":"16ce0b0c-0d4f-4a1e-8f0a-9d3e5f7a1bc0"}"#;
        assert_eq!(m.line(line), line);
        assert_eq!(m.line("x exactly8 y"), "x [redacted] y");
        m.add(b"fake-token-123456789");
        assert_eq!(m.line("x fake-token-123456789 y"), "x [redacted] y");
    }

    use super::*;

    #[test]
    fn seat_environment_keeps_only_its_runtime_auth() {
        assert!(!AgentEnv::Screen.allows("GH_TOKEN".as_ref()));
        assert!(!AgentEnv::Screen.allows("CLAUDE_CODE_OAUTH_TOKEN".as_ref()));
        for rt in Runtime::ALL {
            assert!(AgentEnv::Seat(*rt).allows("PATH".as_ref()));
            assert!(AgentEnv::Seat(*rt).allows("GH_TOKEN".as_ref()));
            assert!(AgentEnv::Seat(*rt).allows("GITHUB_TOKEN".as_ref()));
            assert!(!AgentEnv::Seat(*rt).allows("HGL_AI_HUB_CREDENTIAL".as_ref()));
            assert!(!AgentEnv::Seat(*rt).allows("SSH_AUTH_SOCK".as_ref()));
            assert_eq!(
                AgentEnv::Seat(*rt).allows("ANTHROPIC_API_KEY".as_ref()),
                *rt == Runtime::Claude
            );
            for key in ["OPENAI_API_KEY", "CODEX_API_KEY"] {
                assert_eq!(
                    AgentEnv::Seat(*rt).allows(key.as_ref()),
                    *rt == Runtime::Codex,
                    "{key}"
                );
            }
            assert_eq!(
                AgentEnv::Seat(*rt).allows("KIMI_CODE_HOME".as_ref()),
                *rt == Runtime::Kimi
            );
            assert_eq!(
                AgentEnv::Seat(*rt).allows("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".as_ref()),
                *rt == Runtime::Agy
            );
        }
        let kimi = AgentEnv::Seat(Runtime::Kimi);
        assert!(!kimi.allows("KIMI_MODEL_API_KEY".as_ref()));
        assert!(!kimi.allows("GEMINI_API_KEY".as_ref()));
        // A login profile turn sets its own directory; no inherited login reaches it.
        for key in [
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "CODEX_HOME",
            "OPENAI_API_KEY",
            "CODEX_API_KEY",
        ] {
            assert!(!AgentEnv::Provider.allows(key.as_ref()), "{key}");
        }
        assert!(AgentEnv::Provider.allows("PATH".as_ref()));
    }

    #[test]
    fn seat_environment_preserves_kimi_linux_tool_config() {
        let kimi = AgentEnv::Seat(Runtime::Kimi);
        for key in [
            "CARGO_HOME",
            "RUSTUP_HOME",
            "GH_CONFIG_DIR",
            "GIT_CONFIG_GLOBAL",
            "XDG_CONFIG_HOME",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
        ] {
            assert_eq!(
                kimi.allows(key.as_ref()),
                cfg!(target_os = "linux"),
                "{key}"
            );
            assert!(!AgentEnv::Screen.allows(key.as_ref()), "{key}");
        }
    }

    /// A codex login profile turn (hgl-ai#2453): inherited API keys and the native
    /// `CODEX_HOME` are removed and the profile's directory is set.
    #[test]
    fn codex_login_turn_drops_inherited_keys_and_sets_its_home() {
        let mut spec = sh("", std::path::Path::new("."));
        spec.env = vec![("CODEX_HOME".into(), "profile/codex-b".into())];
        let mut cmd = unattended::command(&spec.program).unwrap();
        cmd.env("OPENAI_API_KEY", "bridge-openai-key")
            .env("CODEX_API_KEY", "bridge-codex-key")
            .env("CODEX_HOME", "native/.codex");
        configure_child_env(
            &mut cmd,
            AgentEnv::Provider,
            &spec,
            Some(
                ["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_HOME", "PATH"]
                    .into_iter()
                    .map(OsString::from),
            ),
        );
        let edits: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        let edit = |key: &str| edits.get(std::ffi::OsStr::new(key)).copied();
        assert_eq!(edit("OPENAI_API_KEY"), Some(None));
        assert_eq!(edit("CODEX_API_KEY"), Some(None));
        assert_eq!(edit("CODEX_HOME"), Some(Some("profile/codex-b".as_ref())));
        assert_eq!(edit("PATH"), None);
    }

    /// A native codex seat signed in by `CODEX_API_KEY` alone keeps the key on the
    /// filtered (macOS) path, as preflight counts it (hgl-ai#2453).
    #[test]
    fn native_codex_seat_keeps_a_key_only_login() {
        let spec = sh("", std::path::Path::new("."));
        let mut cmd = unattended::command(&spec.program).unwrap();
        cmd.env("CODEX_API_KEY", "bridge-codex-key");
        configure_child_env(
            &mut cmd,
            AgentEnv::Seat(Runtime::Codex),
            &spec,
            Some(
                ["CODEX_API_KEY", "HGL_AI_HUB_CREDENTIAL"]
                    .into_iter()
                    .map(OsString::from),
            ),
        );
        let edits: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        let edit = |key: &str| edits.get(std::ffi::OsStr::new(key)).copied();
        assert_eq!(
            edit("CODEX_API_KEY"),
            Some(Some("bridge-codex-key".as_ref()))
        );
        assert_eq!(edit("HGL_AI_HUB_CREDENTIAL"), Some(None));
    }

    #[test]
    fn macos_seat_keeps_task_environment_after_filtering_inherited_values() {
        let mut spec = sh("", std::path::Path::new("."));
        spec.env = vec![
            ("CARGO_TARGET_DIR".into(), "task/build".into()),
            ("HGL_AI_TASK_DIR".into(), "task".into()),
        ];
        let mut cmd = unattended::command(&spec.program).unwrap();
        configure_child_env(
            &mut cmd,
            AgentEnv::Seat(Runtime::Codex),
            &spec,
            Some(
                [
                    "CARGO_TARGET_DIR",
                    "HGL_AI_TASK_DIR",
                    "HGL_AI_HUB_CREDENTIAL",
                ]
                .into_iter()
                .map(OsString::from),
            ),
        );
        let edits: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        let edit = |key: &str| edits.get(std::ffi::OsStr::new(key)).copied();
        assert_eq!(edit("CARGO_TARGET_DIR"), Some(Some("task/build".as_ref())));
        assert_eq!(edit("HGL_AI_TASK_DIR"), Some(Some("task".as_ref())));
        assert_eq!(edit("HGL_AI_HUB_CREDENTIAL"), Some(None));

        let mut agy_spec = sh("", std::path::Path::new("."));
        agy_spec.env = vec![("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".into(), "1".into())];
        let mut agy_cmd = unattended::command(&agy_spec.program).unwrap();
        configure_child_env(
            &mut agy_cmd,
            AgentEnv::Seat(Runtime::Agy),
            &agy_spec,
            Some(
                ["AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "HGL_AI_HUB_CREDENTIAL"]
                    .into_iter()
                    .map(OsString::from),
            ),
        );
        let agy_edits: std::collections::BTreeMap<_, _> = agy_cmd.get_envs().collect();
        assert_eq!(
            agy_edits
                .get(std::ffi::OsStr::new("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"))
                .copied(),
            Some(Some("1".as_ref()))
        );
        assert_eq!(
            agy_edits
                .get(std::ffi::OsStr::new("HGL_AI_HUB_CREDENTIAL"))
                .copied(),
            Some(None)
        );
    }

    /// The `ps` and `lsof` reaper of systems without `/proc`, run here too.
    #[cfg(feature = "integration-tests")]
    #[test]
    #[ignore = "real-process integration"]
    fn the_portable_listing_finds_a_group_and_a_lock_holder() {
        #[cfg(target_os = "macos")]
        if std::env::var_os("HGL_TEST_RESTRICTED_PATH").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "proc::tests::the_portable_listing_finds_a_group_and_a_lock_holder",
                ])
                .env("HGL_TEST_RESTRICTED_PATH", "1")
                .env("PATH", "/usr/bin:/bin")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        use std::os::unix::process::CommandExt;
        let d = tempfile::tempdir().unwrap();
        let lp = d.path().join("turn.lock");
        std::fs::write(&lp, "").unwrap();
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exec 3<\"$0\"; sleep 30", lp.to_str().unwrap()])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let end = std::time::Instant::now() + Duration::from_secs(5);
        let table = loop {
            let t = ps::table();
            if t.iter().any(|(p, g, z)| *p == pid && *g == pid && !z) {
                break t;
            }
            assert!(
                std::time::Instant::now() < end,
                "the table does not list {pid}"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(
            table
                .iter()
                .any(|(p, _, _)| *p == std::process::id() as i32)
        );
        assert!(alive(pid) && !ps::zombie(pid));
        {
            let end = std::time::Instant::now() + Duration::from_secs(5);
            while !ps::holders(&lp).is_ok_and(|holders| holders.iter().any(|&(p, _)| p == pid)) {
                assert!(std::time::Instant::now() < end, "lsof does not name {pid}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let t = TreeId {
            pgid: Some(pid),
            ..TreeId::default()
        };
        assert!(members(&t).contains(&pid));
        imp::signal(&t, libc::SIGKILL);
        let _ = child.wait();
        assert!(!alive(pid));
        assert!(ps::zombie(pid), "gone counts as not running");
    }

    #[test]
    fn the_turn_note_token_is_a_masked_credential() {
        assert!(secret_key(std::ffi::OsStr::new(NOTE_TOKEN_ENV)));
    }

    /// hgl-ai#876 r5: the per-turn endpoint token is a bearer credential; a child that
    /// echoes it to either stream must not put it in the captured output.
    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn the_turn_note_token_is_masked_on_stdout_and_stderr() {
        let d = tempfile::tempdir().unwrap();
        let token = "synthetic-turn-token-0123456789abcdef";
        let mut spec = sh(
            "echo \"out=$HGL_AI_NOTE_TOKEN\"; echo \"err=$HGL_AI_NOTE_TOKEN\" >&2",
            d.path(),
        );
        spec.env.push((NOTE_TOKEN_ENV.into(), token.into()));
        let mut got = Vec::new();
        let r = run(
            &spec,
            limits(10_000, Method::Rlimit),
            no_stop(),
            None,
            &marker("token-mask"),
            None,
            |l| got.push(l.to_string()),
            None,
            None,
        )
        .await;
        assert_eq!(got, ["out=[redacted]"]);
        assert_eq!(r.stderr_tail.trim(), "err=[redacted]");
        assert!(!got.join("\n").contains(token));
        assert!(!r.stderr_tail.contains(token));
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn lines_exit_and_stderr() {
        let d = tempfile::tempdir().unwrap();
        let mut got = Vec::new();
        let script = "echo a; printf 'b\\nc'; echo oops >&2; exit 3";
        let r = run(
            &sh(script, d.path()),
            limits(10_000, Method::Rlimit),
            no_stop(),
            None,
            &marker("t1"),
            None,
            |l| got.push(l.to_string()),
            None,
            None,
        )
        .await;
        assert_eq!(got, ["a", "b", "c"]);
        assert_eq!(r.ended, Ended::Exited(3));
        assert_eq!(r.stderr_tail.trim(), "oops");
        assert!(r.reaped);
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn an_over_long_line_is_skipped_not_fatal() {
        let d = tempfile::tempdir().unwrap();
        let mut got = Vec::new();
        let script = "echo before; head -c 50000 /dev/zero | tr '\\0' x; echo; echo after; head -c 5000 /dev/zero | tr '\\0' y";
        let r = run(
            &sh(script, d.path()),
            limits(10_000, Method::Rlimit),
            no_stop(),
            None,
            &marker("t2"),
            None,
            |l| got.push(l.to_string()),
            None,
            None,
        )
        .await;
        assert_eq!(got, ["before", "after"]);
        assert_eq!(r.long_lines, 2);
        assert!(r.ended.success());
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn helpers_left_after_a_clean_exit_are_reaped() {
        for m in methods() {
            let d = tempfile::tempdir().unwrap();
            let f = d.path().join("pids");
            let script = format!(
                "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > {}; exit 0",
                f.display()
            );
            let r = run(
                &sh(&script, d.path()),
                limits(10_000, m),
                no_stop(),
                None,
                &marker(&format!("t4-{m:?}")),
                None,
                |_| {},
                None,
                None,
            )
            .await;
            assert!(r.ended.success() && r.reaped, "{m:?}");
            assert!(!alive(pids(&f)[0]), "{m:?}");
        }
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn stop_now_and_graceful() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().to_path_buf();
        let go = |script: &'static str, rx| {
            let p = p.clone();
            tokio::spawn(async move {
                run(
                    &sh(script, &p),
                    limits(60_000, Method::Rlimit),
                    rx,
                    None,
                    &marker("t6"),
                    None,
                    |_| {},
                    None,
                    None,
                )
                .await
            })
        };
        let (tx, rx) = watch::channel(Stop::None);
        let h = go("sleep 30", rx);
        tokio::time::sleep(Duration::from_millis(100)).await;
        tx.send(Stop::Now).unwrap();
        assert_eq!(h.await.unwrap().ended, Ended::Stopped);

        let (tx, rx) = watch::channel(Stop::None);
        let h = go("sleep 0.3; exit 0", rx);
        tx.send(Stop::Graceful(Duration::from_secs(5))).unwrap();
        assert!(
            h.await.unwrap().ended.success(),
            "finished within the grace"
        );

        let (tx, rx) = watch::channel(Stop::None);
        let h = go("sleep 30", rx);
        tx.send(Stop::Graceful(Duration::from_millis(100))).unwrap();
        assert_eq!(h.await.unwrap().ended, Ended::ShutdownKilled);
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn a_dropped_run_kills_its_tree() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("pid");
        let script = format!("echo $$ > {}; exec sleep 30", f.display());
        let p = d.path().to_path_buf();
        let slot: TreeSlot = Arc::default();
        let s2 = slot.clone();
        let h = tokio::spawn(async move {
            run(
                &sh(&script, &p),
                limits(60_000, Method::Rlimit),
                no_stop(),
                None,
                &marker("t7"),
                Some(&s2),
                |_| {},
                None,
                None,
            )
            .await
        });
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while pids(&f).is_empty() && std::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        h.abort();
        let _ = h.await;
        let t = slot.lock().unwrap().clone().expect("published");
        assert!(reap(&t, Duration::from_millis(100), Duration::from_secs(5)).await);
        let pid = pids(&f)[0];
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while alive(pid) && std::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!alive(pid));
    }

    #[cfg(feature = "integration-tests")]
    async fn run_plain(spec: &CmdSpec) -> Run {
        run(
            spec,
            limits(10_000, Method::Rlimit),
            no_stop(),
            None,
            &marker("t8"),
            None,
            |_| {},
            None,
            None,
        )
        .await
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn spawn_failures_that_a_retry_cannot_fix() {
        let d = tempfile::tempdir().unwrap();
        for program in ["/nonexistent/agent", "hgl-ai-no-such-agent"] {
            let spec = CmdSpec {
                program: program.into(),
                ..sh("true", d.path())
            };
            let r = run_plain(&spec).await;
            assert!(
                matches!(&r.ended, Ended::CannotStart(m) if m.contains("no such executable")),
                "{:?}",
                r.ended
            );
        }
        // One argument over the system's limit (Linux: 128 KiB; macOS: 1 MiB in all).
        let mut spec = sh("true", d.path());
        spec.args.push("x".repeat(4 << 20).into());
        let r = run_plain(&spec).await;
        assert!(
            matches!(&r.ended, Ended::CannotStart(m) if m.contains("too long")),
            "{:?}",
            r.ended
        );
        // A missing directory may be made again: retried.
        let r = run_plain(&sh("true", &d.path().join("gone"))).await;
        assert!(matches!(r.ended, Ended::SpawnFailed(_)), "{:?}", r.ended);
    }
}
