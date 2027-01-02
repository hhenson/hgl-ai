//! The Kimi half of the nine seat commands and health. The kit's adaptor frame owns
//! dispatch, request validation and JSON output.

use std::ffi::OsStr;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};

use hgl_ai_kit::adaptor::binding::{Binding, model_ok};
use hgl_ai_kit::adaptor::frame::{LoginInput, NotInstalled, Refusal, Vendor, refuse, tags_ok};
use hgl_ai_kit::adaptor::kept;
use hgl_ai_kit::adaptor::login::LoginError;
use hgl_ai_kit::adaptor::proc;
use hgl_ai_kit::command::Ctx;
use hgl_ai_kit::way::Check;
use serde_json::{Value, json};

use crate::kimi::session::{self, Level};
use crate::kimi::{Config, RUNTIME, UNIT, auth, login, renewal, run};

/// The levels of a handover that this adaptor's own tests prove on the real CLI, each
/// for a pair of models: none until #2450 probes them.
pub const PROVEN: &[(&str, &str, &str)] = &[];

#[derive(Default)]
pub struct SeatKimi {
    #[cfg(feature = "integration")]
    stand_in: Option<crate::kimi::Settings>,
}

impl SeatKimi {
    /// Use a disposable native login for the kit's contract player.
    #[cfg(feature = "integration")]
    pub fn stand_in(program: &Path, logins: &Path, account: &str) -> Self {
        Self {
            stand_in: Some(crate::kimi::Settings {
                account: Some(account.into()),
                program: Some(program.to_str().unwrap().to_owned()),
                logins: Some(logins.to_str().unwrap().to_owned()),
                host: Some("test-host".into()),
                ..Default::default()
            }),
        }
    }

    fn config_by(
        &self,
        host_file: Option<&Path>,
        ctx: &Ctx,
        load: impl FnOnce(&Path, &Ctx) -> anyhow::Result<Config>,
    ) -> anyhow::Result<Config> {
        #[cfg(feature = "integration")]
        if let Some(settings) = &self.stand_in {
            let mut fixture = Ctx {
                env: ctx.env.clone(),
                ..Default::default()
            };
            let home = Path::new(settings.logins.as_ref().unwrap())
                .parent()
                .unwrap();
            fixture.env.insert("HOME".into(), home.into());
            return Config::resolve(settings, &fixture);
        }
        let host = match host_file {
            Some(p) => p.to_path_buf(),
            None => hgl_ai_kit::settings::host_file_from(|k| ctx.env.get(OsStr::new(k)).cloned())?,
        };
        load(&host, ctx)
    }
}

impl Vendor for SeatKimi {
    // new-copy: exception: Vendor trait impl boilerplate required by kit::adaptor::frame::Vendor.
    const RUNTIME: &'static str = RUNTIME;
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const PROVEN: &[(&str, &str, &str)] = PROVEN;
    type Config = Config;
    type Args = run::Args;
    type Ready = run::Ready;

    fn load(&self, host_file: Option<&Path>, ctx: &Ctx) -> anyhow::Result<Self::Config> {
        self.config_by(host_file, ctx, Config::load)
    }

    fn look(&self, host_file: Option<&Path>, ctx: &Ctx) -> anyhow::Result<Self::Config> {
        self.config_by(host_file, ctx, Config::look)
    }

    fn version(&self, cfg: &Self::Config) -> Result<String, NotInstalled> {
        version_with(cfg, |confined| runtime(crate::kimi::version(confined)))
    }

    fn parse_run(&self, args: &[String]) -> Result<Self::Args, String> {
        run::Args::parse(args).map_err(|e| e.0)
    }

    fn check_run(&self, cfg: &Self::Config, args: Self::Args) -> Result<Self::Ready, String> {
        run::check(cfg, &args)
    }

    fn prompt(
        &self,
        _cfg: &Self::Config,
        _ready: &Self::Ready,
        input: &mut dyn BufRead,
    ) -> Result<Vec<u8>, String> {
        run::read_prompt(input)
    }

    // new-copy: exception: Vendor trait impl boilerplate required by kit::adaptor::frame::Vendor.
    fn turn(
        &self,
        cfg: &Self::Config,
        ready: &Self::Ready,
        prompt: &[u8],
        line: &mut dyn FnMut(&Value),
    ) -> (bool, Value) {
        match runtime(run::run(cfg, ready, prompt, line)) {
            Ok(outcome) => outcome,
            Err(e) => {
                let why = format!("the runtime: {e}");
                let mut value = run::cannot_start(&why);
                value["error"] = crate::kimi::run_error(&why).into();
                (false, value)
            }
        }
    }

    // new-copy: exception: Vendor trait impl boilerplate required by kit::adaptor::frame::Vendor.
    fn sign_in(
        &self,
        cfg: &Self::Config,
        account: &str,
        by: &str,
        _input: &LoginInput,
        line: &mut dyn FnMut(&Value),
    ) -> Result<Value, Refusal> {
        runtime(async {
            let give_up = login::deadline(cfg);
            login::login(cfg, account, by, give_up, line).await
        })
        .map_err(|e| Refusal {
            code: None,
            error: format!("the runtime: {e}"),
        })?
    }

    fn usage(&self, cfg: &Self::Config, account: &str) -> anyhow::Result<Value> {
        usage_of(cfg, account)
    }

    fn export(&self, cfg: &Self::Config, req: &Value) -> anyhow::Result<Value> {
        export(cfg, req)
    }

    fn import(&self, cfg: &Self::Config, req: &Value) -> anyhow::Result<Value> {
        import(cfg, req)
    }

    fn place(&self, cfg: &Self::Config, account: &str, binding: &Binding) -> anyhow::Result<Value> {
        where_(cfg, account, binding)
    }

    fn forget(
        &self,
        cfg: &Self::Config,
        account: &str,
        binding: &Binding,
    ) -> anyhow::Result<Value> {
        forget(cfg, account, binding)
    }

    fn checks(&self, cfg: anyhow::Result<Self::Config>) -> Vec<Check> {
        checks(cfg)
    }
}

fn describe_tempdir(cfg: &Config) -> io::Result<tempfile::TempDir> {
    if let Some((_, dir)) = cfg.env.iter().find(|(k, v)| k == "TMPDIR" && !v.is_empty()) {
        return tempfile::tempdir_in(dir);
    }
    tempfile::tempdir()
}

fn version_with(
    cfg: &Config,
    probe: impl FnOnce(&Config) -> anyhow::Result<Result<String, NotInstalled>>,
) -> Result<String, NotInstalled> {
    let other = |why| NotInstalled {
        not_installed: false,
        why,
    };
    // Run with a disposable empty HOME so a confined launch does not fail on an
    // ungranted `[seat-kimi] home` (#2847).
    let empty =
        describe_tempdir(cfg).map_err(|e| other(format!("version probe directory: {e}")))?;
    let mut confined = cfg.clone();
    confined.home = empty.path().to_path_buf();
    confined.env.retain(|(key, _)| key != "HOME");
    confined.env.push(("HOME".into(), empty.path().into()));
    match probe(&confined) {
        Ok(result) => result,
        Err(e) => Err(other(format!("the runtime: {e}"))),
    }
}

fn runtime<T>(f: impl std::future::Future<Output = T>) -> anyhow::Result<T> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(rt.block_on(f))
}

fn login_of(cfg: &Config, account: &str, missing: Option<&'static str>) -> anyhow::Result<PathBuf> {
    cfg.checked(account).map_err(|e| {
        // The native directory is gone, which signs the login out like any other way.
        if matches!(e, LoginError::Missing(_))
            && cfg.account.as_deref() == Some(account)
            && let Ok(login) = cfg.logins.checked(account)
            && let Err(e) = settle(cfg, &login)
        {
            tracing::warn!("taking the bindings' logins away: {e}");
        }
        login_error(e, account, missing)
    })
}

fn store_of(cfg: &Config, account: &str, missing: &'static str) -> anyhow::Result<Option<PathBuf>> {
    if cfg.account.as_deref() != Some(account) {
        return Err(refuse(
            Some(missing),
            format!("no login for the account {account}"),
        ));
    }
    match cfg.logins.checked(account) {
        Ok(dir) => Ok(Some(dir)),
        Err(LoginError::Missing(_)) => {
            cfg.check_login(account)
                .map_err(|e| login_error(e, account, Some(missing)))?;
            Ok(None)
        }
        Err(e) => Err(login_error(e, account, Some(missing))),
    }
}

fn login_error(e: LoginError, account: &str, missing: Option<&'static str>) -> anyhow::Error {
    match e {
        LoginError::Missing(_) => refuse(missing, format!("no login for the account {account}")),
        e => refuse(None, format!("the login of {account}: {e}")),
    }
}

fn binding_of(req: &Value) -> anyhow::Result<Binding> {
    Binding::from_value(&req["binding"]).map_err(|e| refuse(None, e))
}

fn str_of<'a>(req: &'a Value, k: &str) -> &'a str {
    req[k].as_str().unwrap_or_default()
}

fn usage_of(cfg: &Config, account: &str) -> anyhow::Result<Value> {
    expire(cfg, account);
    let login = login_of(cfg, account, Some("no-login"))?;
    // The bridge calls this at its own interval, which renews an idle login too.
    let held = settle(cfg, &login)?;
    let refused = held.as_ref().is_some_and(renewal::Held::is_refused);
    let got = runtime(crate::kimi::usage::collect(cfg, account, refused))?;
    match got {
        Ok(record) => {
            if let Some(held) = held {
                held.named(&record.account);
            }
            Ok(serde_json::to_value(record)?)
        }
        Err(s) if s.code == Some("not-signed-in") => Err(refuse(
            s.code,
            format!("the login {account} is not signed in"),
        )),
        Err(s) => Err(refuse(s.code, s.why)),
    }
}

/// Without it the command still does its own work, so a failure is a warning.
fn settle<'a>(cfg: &'a Config, login: &'a Path) -> anyhow::Result<Option<renewal::Held<'a>>> {
    let held = runtime(renewal::settle(cfg, login))?;
    Ok(held
        .map_err(|e| tracing::warn!("the login's sign-in: {e}"))
        .ok())
}

fn expire(cfg: &Config, account: &str) {
    if cfg.account.as_deref() != Some(account) {
        return;
    }
    let gone = match (&cfg.kept.unsure, cfg.logins.checked(account)) {
        (_, Err(LoginError::Missing(_))) => return,
        (Some(why), _) => Err(io::Error::other(why.clone())),
        (None, Err(e)) => Err(io::Error::other(e.to_string())),
        (None, Ok(login)) => session::expire(&login, cfg.keep_transcripts(), (cfg.clock)()),
    };
    if let Err(e) = gone {
        tracing::warn!("deleting the old transcripts: {e}");
    }
}

fn in_words(time: std::time::Duration) -> String {
    match time.as_secs() {
        t if t % 86_400 == 0 => format!("{}d", t / 86_400),
        t if t % 3600 == 0 => format!("{}h", t / 3600),
        t => format!("{t}s"),
    }
}

fn export(cfg: &Config, req: &Value) -> anyhow::Result<Value> {
    let account = str_of(req, "account");
    let b = binding_of(req)?;
    let login = store_of(cfg, account, "no-session")?
        .ok_or_else(|| refuse(Some("no-session"), "no sessions for this account"))?;
    let out = Path::new(str_of(req, "out"));
    let e = session::export(&login, &b, str_of(req, "session"), out)
        .map_err(|r| refuse(r.code, r.error))?;
    Ok(json!({
        "tags": {
            "runtime": RUNTIME,
            "runtime_version": e.runtime_version,
            "model": e.tag.model,
            "account": account,
        },
        "bytes": e.bytes,
        "sha256": e.sha256,
    }))
}

fn import(cfg: &Config, req: &Value) -> anyhow::Result<Value> {
    let tags = &req["tags"];
    tags_ok(tags).map_err(|e| refuse(Some("not-accepted"), e))?;
    if tags["runtime"] != RUNTIME {
        return Err(refuse(
            Some("not-accepted"),
            "a session of another runtime is task-only here",
        ));
    }
    let level = match str_of(req, "level") {
        "full" => Level::Full,
        _ => Level::Replay,
    };
    let from = tags["model"].as_str().unwrap_or_default();
    let model = match req.get("model") {
        None => from,
        Some(m) => m.as_str().ok_or_else(|| {
            refuse(
                Some("not-accepted"),
                "the request's model is not a model's name",
            )
        })?,
    };
    if !model_ok(model) {
        return Err(refuse(
            Some("not-accepted"),
            "the model is not a model's name",
        ));
    }
    let b = binding_of(req)?;
    let login = login_of(cfg, str_of(req, "account"), Some("not-accepted"))?;
    let bytes =
        read_bundle(Path::new(str_of(req, "in"))).map_err(|e| refuse(Some("bad-bundle"), e))?;
    let version = tags["runtime_version"].as_str().unwrap_or("unknown");
    let tag = session::import(
        &login,
        &b,
        &bytes,
        level,
        session::Origin {
            model: from,
            version,
        },
        model,
        (cfg.clock)(),
    )
    .map_err(|r| refuse(r.code, r.error))?;
    Ok(json!({ "session": tag.name, "level": str_of(req, "level") }))
}

fn read_bundle(p: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(p)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    let meta = f.metadata().map_err(|e| format!("{}: {e}", p.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", p.display()));
    }
    let mut buf = Vec::new();
    f.take(session::MAX_BUNDLE + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    if buf.len() as u64 > session::MAX_BUNDLE {
        return Err(format!("{} is too large for a bundle", p.display()));
    }
    Ok(buf)
}

/// The binding's directory, made ready: cap is given it before the run.
/// Kimi keeps private copies of `config.toml` and the active credential inside `dir`,
/// so a confined run needs no extra files outside `dir`.
fn where_(cfg: &Config, account: &str, b: &Binding) -> anyhow::Result<Value> {
    // The run would not find it: better refused here, with nothing done, than after the launch.
    if let Some(why) = &cfg.apart {
        return Err(refuse(None, why.as_str()));
    }
    expire(cfg, account);
    let login = login_of(cfg, account, Some("no-login"))?;
    let unusable = |e| refuse(None, format!("the binding's directory: {e}"));
    let held = match settle(cfg, &login)? {
        Some(held) => held,
        None => renewal::Held::lock(cfg, &login)
            .map_err(|e| refuse(None, format!("the lock of the login {account}: {e}")))?,
    };
    let claim = session::claim(&login, b).map_err(unusable)?;
    if !held.is_signed_in() {
        if let Some(dir) = claim.held()
            && let Err(e) = held.place(dir)
        {
            tracing::warn!("taking the binding's login away: {e}");
        }
        return Err(refuse(
            Some("no-login"),
            format!("the login of {account} is not signed in"),
        ));
    }
    let dir = claim.make().and_then(session::ready).map_err(unusable)?;
    held.place(&dir)
        .map_err(|e| refuse(None, format!("binding login: {e}")))?;
    session::settle(&login, b, &dir);
    session::carry_forgotten(&login, b, &dir);
    session::carry_settings(&dir, &cfg.logins.root);
    Ok(json!({
        "dir": dir.to_string_lossy(),
        "login_files": [],
    }))
}

fn forget(cfg: &Config, account: &str, b: &Binding) -> anyhow::Result<Value> {
    let forgotten = match store_of(cfg, account, "no-login")? {
        Some(login) => {
            // The binding can hold the only sign-in that still works. Without it, and while a
            // run can still write one, nothing goes.
            let failed = |e| refuse(None, format!("keeping the login's sign-in: {e}"));
            let held = runtime(renewal::settle(cfg, &login))?.map_err(failed)?;
            let forgotten = session::forget(&login, b, (cfg.clock)(), |dir| held.save_offers(dir))
                .map_err(|e| refuse(None, format!("forgetting: {e}")))?;
            drop(held);
            expire(cfg, account);
            forgotten
        }
        None => false,
    };
    Ok(json!({ "forgotten": forgotten }))
}

fn checks(config: anyhow::Result<Config>) -> Vec<Check> {
    let cfg = match config {
        Ok(c) => c,
        Err(e) => {
            return vec![Check::fail(
                "settings",
                format!("{e:#}"),
                format!("correct [{UNIT}] of the host file"),
            )];
        }
    };
    let cleanup = cfg.cleanup();
    let in_force = format!(
        "usage_timeout {:?}, login_timeout {:?}, cleanup_timeout {:?}, drain_timeout {:?}, \
         keep_transcripts {}",
        cfg.usage_timeout(),
        cfg.login_timeout(),
        cleanup.gone,
        cleanup.drain,
        in_words(cfg.keep_transcripts())
    );
    let bad: Vec<_> = cfg
        .kept
        .bad()
        .map(|(name, why)| format!("{name}: {why}"))
        .collect();
    let mut out = vec![if bad.is_empty() {
        Check::ok("settings", format!("[{UNIT}] reads: {in_force}"))
    } else {
        Check::warn(
            "settings",
            format!("{}. In force: {in_force}", bad.join(", ")),
            format!("correct [{UNIT}] of the host file"),
        )
    }];
    if let Some(why) = &cfg.kept.unsure {
        let file = cfg.logins.root.join(kept::FILE);
        out.push(Check::warn(
            "transcripts",
            format!("no transcript of an ended task is deleted: {why}"),
            format!(
                "correct [{UNIT}] of the host file, and make {} a file that can be replaced",
                file.display()
            ),
        ));
    }
    let spec = proc::CmdSpec {
        program: cfg.program.clone(),
        args: Vec::new(),
        env: cfg.env.clone(),
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        input: Vec::new(),
    };
    out.push(match proc::missing_program(&spec) {
        None => Check::ok("cli", format!("{} is there", cfg.program.display())),
        Some(why) => Check::warn("cli", why, "install Kimi Code CLI, or set program"),
    });
    out.push(if cfg.account.is_some() {
        Check::ok("login-dir", "one native login per OS user")
    } else {
        Check::warn(
            "login-dir",
            "no account selected",
            "set account in [seat-kimi]",
        )
    });
    if let Some(why) = &cfg.apart {
        out.push(Check::fail(
            "home",
            why.as_str(),
            format!("set home in [{UNIT}] of the host file"),
        ));
    }
    out.push(if cfg.usage.is_some() {
        Check::ok("usage", "[seat-kimi.usage] regions configured")
    } else {
        Check::warn(
            "usage",
            "no [seat-kimi.usage] regions configured",
            "add [seat-kimi.usage] (managed, default_region, regions) to the host file",
        )
    });
    let native = cfg.home.join(auth::NATIVE);
    out.push(match auth::check_dirs(&native) {
        Ok(()) if auth::safe_login(&native) => {
            if auth::signed_in(&native, cfg.managed()) {
                Check::ok("logins", "the native login is signed in")
            } else {
                Check::warn(
                    "logins",
                    "the native login is not signed in",
                    "seat-kimi login",
                )
            }
        }
        Ok(()) => Check::fail(
            "logins",
            "the native login is unsafe",
            "check permissions, ownership and symlinks in the native login",
        ),
        Err(LoginError::Missing(_)) => Check::warn("logins", "no login yet", "seat-kimi login"),
        Err(LoginError::Unusable(_)) => Check::fail(
            "logins",
            "the native login directory is unsafe",
            "check the native login",
        ),
    });
    match unsafe_root(&cfg.logins.root) {
        Some(why) => out.push(Check::fail(
            "logins-root",
            format!("{} {why}", cfg.logins.root.display()),
            format!(
                "make it a directory of your own with mode 0700, or correct logins in [{UNIT}]"
            ),
        )),
        None => out.extend(left_behind(&cfg)),
    }
    out
}

fn unsafe_root(root: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    let root: PathBuf = root.components().collect();
    match root.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => Some(format!("cannot be inspected: {e}")),
        Ok(m) if m.is_symlink() => Some("is a symlink".into()),
        Ok(m) if !m.is_dir() => Some("is not a directory".into()),
        // SAFETY: geteuid has no preconditions.
        Ok(m) if m.uid() != unsafe { libc::geteuid() } => Some("belongs to another user".into()),
        Ok(m) if m.mode() & 0o022 != 0 => Some(format!(
            "can be written by other users: mode {:04o}",
            m.mode() & 0o7777
        )),
        Ok(_) => None,
    }
}

fn left_behind(cfg: &Config) -> Vec<Check> {
    let Some(account) = &cfg.account else {
        return Vec::new();
    };
    let login = match cfg.logins.checked(account) {
        Ok(login) => login,
        Err(LoginError::Missing(_)) => return Vec::new(),
        Err(LoginError::Unusable(why)) => {
            return vec![Check::fail(
                "bindings",
                format!("the bindings of {account} cannot be used: {why}"),
                format!("check {}", cfg.logins.dir(account).display()),
            )];
        }
    };
    let found = match session::leftovers(&login) {
        Ok(found) => found,
        Err(e) => {
            return vec![Check::warn(
                "bindings",
                format!("the bindings of {account} cannot be read: {e}"),
                format!("check {}", login.join("sessions").display()),
            )];
        }
    };
    let mut out = Vec::new();
    if !found.imports.is_empty() {
        out.push(Check::warn(
            "imports",
            format!(
                "an unfinished import (.hgl-import) blocks export and turns of {}",
                found.imports.join(", ")
            ),
            "if no import is running, retry the import, or forget the binding",
        ));
    }
    if found.ending > 0 {
        out.push(Check::warn(
            "ending",
            format!(
                "an interrupted forget left entries in {}: {}",
                login.join(session::ENDING).display(),
                found.ending
            ),
            "the next forget, where or usage finishes it",
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kimi::testing::sign_in_native;
    use hgl_ai_kit::adaptor::frame::{self, Frame};
    use hgl_ai_kit::command::{Command as _, WithValue};

    fn ctx(args: &[&str], request: Option<Value>, host_file: Option<PathBuf>) -> Ctx {
        Ctx {
            json: true,
            args: args.iter().map(|s| s.to_string()).collect(),
            request,
            host_file,
            ..Ctx::default()
        }
    }

    fn call(args: &[&str], input: &[u8]) -> (i32, Vec<Value>, String) {
        let argv: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = frame::main::<SeatKimi>(
            &argv,
            Box::new(io::Cursor::new(input.to_vec())),
            &mut stdout,
            &mut stderr,
        );
        let stdout = String::from_utf8(stdout).unwrap();
        let lines = stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (code, lines, String::from_utf8(stderr).unwrap())
    }

    fn binding(seat: Value) -> Value {
        json!({"seat": seat, "number": 2})
    }

    fn worker() -> Value {
        binding(json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}))
    }

    fn worker_binding() -> Binding {
        Binding::from_value(&worker()).unwrap()
    }

    fn cfg(root: &Path) -> Config {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut cfg = Config::resolve(
            &crate::kimi::Settings {
                account: Some("kimi-a".into()),
                logins: Some(root.join("logins").to_string_lossy().into_owned()),
                program: Some("/nonexistent/kimi".into()),
                host: Some("h".into()),
                ..Default::default()
            },
            &Ctx {
                env: [("HOME".into(), root.into())].into(),
                ..Default::default()
            },
        )
        .unwrap();
        cfg.clock = || chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        cfg
    }

    fn code(e: &anyhow::Error) -> Value {
        e.downcast_ref::<WithValue>().unwrap().value["code"].clone()
    }

    #[test]
    fn frame_wires_seat_kimi_for_run_login_accepts_and_where() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        std::fs::write(
            &host,
            format!(
                "[seat-kimi]\nhome = \"{}\"\naccount = \"kimi-a\"\nlogins = \"{}\"\nprogram = \"{}\"\n",
                home.display(),
                home.join("logins").display(),
                home.join("no-kimi").display()
            ),
        )
        .unwrap();
        let host_s = host.to_str().unwrap();

        let (exit, out, _) = call(&["--host-file", host_s, "run", "--model", "m"], b"prompt");
        assert_eq!((exit, out.len()), (1, 1));
        let ended = &out[0]["ended"];
        assert_eq!(ended["kind"], "cannot-start");
        assert!(ended["why"].as_str().unwrap().contains("--account"));

        let login_req = home.join("login.json");
        std::fs::write(&login_req, r#"{"account":"kimi-a","by":"pasted"}"#).unwrap();
        let login_args = [
            "login",
            "--request",
            login_req.to_str().unwrap(),
            "--host-file",
            host_s,
        ];
        let (exit, out, _) = call(&login_args, b"");
        assert_eq!(exit, 1);
        assert_eq!(out[0]["code"], "not-available");

        let (exit, out, _) = call(
            &["--host-file", host_s, "usage", "--account", "kimi-a"],
            b"",
        );
        assert_eq!(exit, 1);
        assert_eq!(out[0]["code"], "no-login");

        let tags = json!({"runtime": "kimi", "runtime_version": "2.8.1",
                          "model": "kimi-code/k3.1-pro", "account": "kimi-a"});
        let accepts_req = json!({"tags": tags, "account": "kimi-b", "model": "kimi-code/k3.1-pro"});
        let done = Frame::<SeatKimi>::default()
            .run(&ctx(&["accepts"], Some(accepts_req), Some(host.clone())))
            .unwrap();
        assert_eq!(done.value, json!({"levels": ["task-only"]}));
        let bad = json!({"tags": {"runtime": "other", "runtime_version": "1",
                                  "model": "m", "account": "a"},
                         "account": "kimi-b", "model": "m"});
        let e = Frame::<SeatKimi>::default()
            .run(&ctx(&["accepts"], Some(bad), Some(host.clone())))
            .unwrap_err();
        assert_eq!(
            e.downcast_ref::<WithValue>().unwrap().value["code"],
            "bad-tags"
        );
    }

    /// #2847: describe uses an empty temporary HOME rather than `[seat-kimi] home`.
    #[test]
    fn describe_runs_probe_with_disposable_empty_home() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        let original = cfg.home.clone();
        let v = version_with(&cfg, |confined| {
            assert_ne!(confined.home, original);
            assert!(confined.home.is_dir());
            assert!(
                confined
                    .env
                    .iter()
                    .any(|(k, v)| k == "HOME" && Path::new(v) == confined.home)
            );
            Ok(Ok("2.8.1".into()))
        })
        .unwrap();
        assert_eq!(v, "2.8.1");
    }

    /// Item 9 of #2416 (updated by #4801): where and forget refuse a control seat with a
    /// repo and issue, and signed-out `where` refuses with `no-login`.
    #[test]
    fn where_and_forget_refuse_a_control_seat_with_a_topic() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        hgl_ai_kit::adaptor::login::private_dir(&cfg.home.join(auth::NATIVE)).unwrap();
        let host = cfg.home.join("host.toml");
        std::fs::write(
            &host,
            format!(
                "[seat-kimi]\nhome = \"{}\"\naccount = \"kimi-a\"\nlogins = \"{}\"\nprogram = \"/nonexistent/kimi\"\n",
                cfg.home.display(),
                cfg.logins.root.display()
            ),
        )
        .unwrap();
        let control = json!({"account": "kimi-a",
                             "binding": binding(json!({"kind": "control", "name": "triage",
                                                       "repo": "demo", "issue": 12}))});
        for verb in ["where", "forget"] {
            let e = Frame::<SeatKimi>::default()
                .run(&ctx(&[verb], Some(control.clone()), Some(host.clone())))
                .unwrap_err();
            let v = &e.downcast_ref::<WithValue>().unwrap().value;
            assert!(
                v["error"].as_str().unwrap().contains("a control seat"),
                "{v}"
            );
        }
        let b = worker_binding();
        let e = where_(&cfg, "kimi-a", &b).unwrap_err();
        assert_eq!(code(&e), "no-login");
        assert_eq!(e.to_string(), "the login of kimi-a is not signed in");
        assert_eq!(
            forget(&cfg, "kimi-a", &b).unwrap(),
            json!({"forgotten": false})
        );

        sign_in_native(&cfg.home);
        let placed = where_(&cfg, "kimi-a", &b).unwrap();
        let dir = placed["dir"].as_str().unwrap().to_owned();
        assert!(Path::new(&dir).is_dir());
        assert!(dir.ends_with("sessions/worker.impl.demo.12.2"), "{dir}");
        assert_eq!(placed["login_files"], json!([]));
    }

    /// A home that a confined run would not find stops `where`, before anything is made.
    #[test]
    fn where_refuses_a_home_that_no_run_would_find() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = cfg(d.path());
        sign_in_native(&cfg.home);
        cfg.apart = Some("set home".into());
        let e = where_(&cfg, "kimi-a", &worker_binding()).unwrap_err();
        assert_eq!(e.to_string(), "set home");
        assert!(!cfg.logins.root.exists());
        assert!(
            checks(Ok(cfg))
                .iter()
                .any(|check| format!("{check:?}").contains("set home"))
        );
    }

    /// Item 12 of #2416: replay a session to another model on the same account.
    #[test]
    fn replay_moves_a_session_to_another_model_on_the_same_account() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        sign_in_native(&cfg.home);
        let b1 = binding(json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}));
        let b2 = json!({
            "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12},
            "number": 3,
        });
        let parsed_b1 = Binding::from_value(&b1).unwrap();
        let w = where_(&cfg, "kimi-a", &parsed_b1).unwrap();
        assert_eq!(w["login_files"], json!([]));
        let dir = PathBuf::from(w["dir"].as_str().unwrap());
        let login = cfg.checked("kimi-a").unwrap();
        let held = session::prepare(&login, &parsed_b1).unwrap();
        let at = dir.join(".kimi-code/sessions/wd_src_0123456789ab/s1");
        hgl_ai_kit::adaptor::login::private_dir(&at.join("agents/main")).unwrap();
        std::fs::write(at.join("state.json"), r#"{"id":"s1","cwd":"/w/src"}"#).unwrap();
        std::fs::write(
            at.join("agents/main/wire.jsonl"),
            r#"{"type":"context.append_message","message":{"role":"user","content":"hello"}}"#,
        )
        .unwrap();
        session::save(
            &login,
            &parsed_b1,
            &held,
            &session::Tag {
                name: parsed_b1.session_name("kimi-code/k3.1-pro"),
                id: "s1".into(),
                model: "kimi-code/k3.1-pro".into(),
                runtime_version: Some("2.8.1".into()),
            },
        )
        .unwrap();
        drop(held);

        let bundle = d.path().join("exported.jsonl");
        let exp = export(
            &cfg,
            &json!({
                "account": "kimi-a",
                "binding": b1,
                "session": "s1",
                "out": bundle.to_str().unwrap(),
            }),
        )
        .unwrap();
        assert_eq!(exp["tags"]["runtime"], "kimi");
        assert_eq!(exp["tags"]["model"], "kimi-code/k3.1-pro");

        let imp = import(
            &cfg,
            &json!({
                "account": "kimi-a",
                "binding": b2,
                "level": "replay",
                "in": bundle.to_str().unwrap(),
                "tags": exp["tags"],
                "model": "kimi-code/k3",
            }),
        )
        .unwrap();
        assert_eq!(imp["level"], "replay");
        assert_eq!(imp["session"], "kimi-code/k3-[impl-demo#12]");
    }
}
