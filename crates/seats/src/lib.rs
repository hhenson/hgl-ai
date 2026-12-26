//! Runtime adapters, process supervision, sandboxing and usage for a seat.

pub mod adapter;
pub mod proc;
pub mod seatbelt;
pub mod usage;

use std::fs::File;
use std::path::{Path, PathBuf};

use hgl_ai_config::provider::{self, OauthToken, ProviderEnv};
use hgl_ai_config::{Config, Resolved};
use hgl_ai_proto::Runtime;
use hgl_ai_usage::auth::ProbeCredentials;
use tokio::sync::watch;

use self::adapter::capture::{Capture, Captured, LiveCapture};
use self::adapter::{Parsed, Parser, TurnInput};
use self::proc::{AgentLaunch, Auth, CmdSpec, Limits, Run, Stop, TreeSlot, TurnLock};

pub fn runtime_program(runtime: Runtime) -> PathBuf {
    if runtime == Runtime::Kimi
        && let Ok(home) = hgl_ai_seatbelt::service_home()
    {
        let program = hgl_ai_config::AccountPaths::default()
            .runtime_home(&home, runtime)
            .join("bin")
            .join(runtime.as_str());
        if proc::executable(&program) {
            return program;
        }
    }
    runtime.as_str().into()
}

/// Resolve the model login before the role records the turn's authorship.
pub enum TurnAuth {
    Native,
    Provider(ProviderEnv),
    /// A login profile's checked directory, for the runtime's login variable.
    Login(Runtime, PathBuf),
    Token(OauthToken),
}

impl TurnAuth {
    pub fn resolve(
        cfg: &Config,
        resolved: &Resolved,
        writable: &[PathBuf],
    ) -> Result<Self, String> {
        let Some(name) = &resolved.profile else {
            return Ok(Self::Native);
        };
        let profile = &cfg.profile[name];
        if let Some(token_file) = &profile.oauth_token_file {
            let path = hgl_ai_config::expand(token_file).map_err(|_| "invalid OAuth token path")?;
            return provider::load_oauth_token(&path, writable)
                .map(Self::Token)
                .map_err(|e| format!("profile: {e}"));
        }
        let auth = if let Some(env_file) = &profile.env_file {
            let path = hgl_ai_config::expand(env_file).map_err(|_| "invalid provider env path")?;
            Self::Provider(provider::load(&path, writable).map_err(|e| format!("provider: {e}"))?)
        } else {
            let (runtime, dir) = hgl_ai_config::login::checked_dir(cfg, name)
                .map_err(|e| format!("profile: {e}"))?;
            if runtime != resolved.runtime {
                return Err(format!("profile: {name} is a {runtime} login"));
            }
            Self::Login(runtime, dir)
        };
        if let Some(selected) = auth.state() {
            let selected = selected
                .canonicalize()
                .map_err(|_| "invalid profile directory")?;
            if seatbelt::profile_dirs(cfg).iter().any(|(other, dir)| {
                other != name && (dir.starts_with(&selected) || selected.starts_with(dir))
            }) {
                return Err("profile directories must be separate".into());
            }
        }
        Ok(auth)
    }

    fn state(&self) -> Option<&Path> {
        match self {
            Self::Provider(env) => Some(Path::new(env.config_dir())),
            Self::Login(_, path) => Some(path),
            Self::Native | Self::Token(_) => None,
        }
    }

    fn command(&self, program: &Path, input: &TurnInput<'_>) -> CmdSpec {
        let mut spec = adapter::command_with_policy(program, input, cfg!(target_os = "macos"));
        match self {
            Self::Native => {}
            Self::Provider(env) => spec
                .env
                .extend(env.entries().map(|(k, v)| (k.into(), v.into()))),
            Self::Login(runtime, dir) => {
                if let Some(key) = hgl_ai_config::login::variable(*runtime) {
                    spec.env.push((key.into(), dir.into()));
                }
            }
            Self::Token(token) => spec
                .env
                .push((OauthToken::ENV.into(), token.value().into())),
        }
        spec
    }
}

pub struct TurnRun<'a> {
    pub limits: Limits,
    pub stop: watch::Receiver<Stop>,
    pub lock: &'a dyn TurnLock,
    pub marker: &'a str,
    pub slot: &'a TreeSlot,
    pub out_log: Option<File>,
    pub err_log: Option<File>,
    /// Filled while the turn runs.
    pub live: &'a LiveCapture,
    /// Agent stdout events, independent of whether turn capture is enabled.
    pub activity: Option<&'a watch::Sender<tokio::time::Instant>>,
}

pub struct TurnOutput {
    pub run: Run,
    pub parsed: Parsed,
    pub captured: Captured,
}

/// A prepared model invocation. The role may add its environment and serve its
/// note endpoint beside the run. The seat owns the adapter and its output.
pub struct Turn<'a> {
    runtime: Runtime,
    auth: &'a TurnAuth,
    pub spec: CmdSpec,
    capture: bool,
}

impl<'a> Turn<'a> {
    pub fn new(auth: &'a TurnAuth, program: &Path, input: &TurnInput<'_>) -> Self {
        Self {
            runtime: input.resolved.runtime,
            auth,
            spec: auth.command(program, input),
            capture: input.capture,
        }
    }

    pub fn sandbox(
        &self,
        cfg: &Config,
        opts: &seatbelt::LaunchOptions<'_>,
        work: &Path,
        writable: &[PathBuf],
    ) -> std::io::Result<Option<hgl_ai_seatbelt::Launch>> {
        seatbelt::seat(
            cfg,
            opts,
            self.runtime,
            work,
            writable,
            false,
            self.auth.state(),
        )
    }

    pub async fn run(
        &self,
        credentials: &ProbeCredentials,
        sandbox: Option<&hgl_ai_seatbelt::Launch>,
        io: TurnRun<'_>,
    ) -> TurnOutput {
        let login;
        let auth = match self.auth {
            TurnAuth::Native => Auth::Native(credentials),
            TurnAuth::Provider(env) => Auth::Provider(env),
            TurnAuth::Login(runtime, dir) => {
                login = credentials.login(*runtime, dir);
                Auth::Login(&login)
            }
            TurnAuth::Token(token) => Auth::Token(token),
        };
        let mut parser = Parser::new(self.runtime);
        let mut capture = Capture::new(self.runtime, self.capture);
        let run = proc::run_agent(
            self.runtime,
            auth,
            &self.spec,
            &proc::Masker::default(),
            AgentLaunch::Seat(sandbox),
            io.limits,
            io.stop,
            Some(io.lock),
            io.marker,
            Some(io.slot),
            |line| {
                if let Some(activity) = io.activity
                    && !line.trim().is_empty()
                {
                    activity.send_replace(tokio::time::Instant::now());
                }
                parser.line(line);
                capture.line(line);
                capture.share(io.live);
            },
            io.out_log,
            io.err_log,
        )
        .await;
        let parsed = parser.finish(run.ended.success(), &run.stderr_tail);
        TurnOutput {
            run,
            parsed,
            captured: capture.finish(),
        }
    }
}

pub fn exit_diagnostic(
    runtime: Runtime,
    code: i32,
    error: &str,
    stderr_tail: &str,
    sandboxed: bool,
) -> String {
    if runtime == Runtime::Kimi {
        return match code {
            4 => "Kimi session is in use".into(),
            0 => "Kimi exited without a successful session result".into(),
            _ => format!("Kimi turn failed (exit {code})"),
        };
    }
    let tail = stderr_tail
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    let message = format!("exit {code}: {error} {tail}");
    if sandboxed {
        format!(
            "Seatbelt seat: {}",
            hgl_ai_proto::redact::single_line(message.trim(), 512)
        )
    } else {
        message.trim().to_string()
    }
}
