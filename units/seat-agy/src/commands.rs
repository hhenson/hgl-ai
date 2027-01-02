//! The Agy half of the nine seat commands and health. The kit's adaptor frame owns
//! dispatch, request validation and JSON output.

use std::ffi::OsStr;
use std::io::{self, BufRead, Read as _};
use std::path::{Path, PathBuf};

use hgl_ai_kit::command::Ctx;
use hgl_ai_kit::way::Check;
use serde_json::{Value, json};

use crate::agy::session::{self, Level};
use crate::agy::{Config, RUNTIME, UNIT, login, run};
use hgl_ai_kit::adaptor::binding::{Binding, model_ok};
use hgl_ai_kit::adaptor::frame::{LoginInput, NotInstalled, Refusal, Vendor, refuse, tags_ok};
use hgl_ai_kit::adaptor::kept;
use hgl_ai_kit::adaptor::login::LoginError;
use hgl_ai_kit::adaptor::proc;

/// The levels of a handover that this adaptor's own tests prove on the real CLI, each
/// for a pair of models: none until #2450 probes them.
pub const PROVEN: &[(&str, &str, &str)] = &[];

#[derive(Default)]
pub struct SeatAgy {
    #[cfg(feature = "integration")]
    stand_in: Option<crate::agy::Settings>,
}

impl SeatAgy {
    /// Use a disposable native login for the kit’s contract player.
    #[cfg(feature = "integration")]
    pub fn stand_in(program: &Path, logins: &Path, account: &str) -> Self {
        Self {
            stand_in: Some(crate::agy::Settings {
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

impl Vendor for SeatAgy {
    // new-copy: exception: required Vendor trait implementation for seat-agy (shares trait shape with seat-codex).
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
        version_with(cfg, |confined| runtime(crate::agy::version(confined)))
    }

    fn parse_run(&self, args: &[String]) -> Result<Self::Args, String> {
        run::Args::parse(args).map_err(|e| e.0)
    }

    fn check_run(&self, cfg: &Self::Config, args: Self::Args) -> Result<Self::Ready, String> {
        runtime(run::check(cfg, &args)).map_err(|e| format!("the runtime: {e}"))?
    }

    fn prompt(
        &self,
        cfg: &Self::Config,
        _ready: &Self::Ready,
        input: &mut dyn BufRead,
    ) -> Result<Vec<u8>, String> {
        run::read_prompt(input, cfg.max_prompt)
    }

    // new-copy: exception: required Vendor trait implementation for seat-agy (shares trait shape with seat-codex).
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
                value["error"] = crate::agy::run_error(&why).into();
                (false, value)
            }
        }
    }

    // new-copy: exception: required Vendor trait implementation for seat-agy (shares trait shape with seat-codex).
    fn sign_in(
        &self,
        cfg: &Self::Config,
        account: &str,
        by: &str,
        input: &LoginInput,
        line: &mut dyn FnMut(&Value),
    ) -> Result<Value, Refusal> {
        const MAX_CODE: u64 = 4096;
        let pasted = async {
            input.prepare().await;
            let mut code = String::new();
            let n = io::BufReader::new(input)
                .take(MAX_CODE + 1)
                .read_line(&mut code)
                .ok()?;
            (n > 0 && n <= MAX_CODE as usize).then_some(code)
        };
        runtime(async {
            let give_up = login::deadline(cfg);
            login::login(cfg, account, by, give_up, line, pasted).await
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
    // Run with a disposable empty HOME so Seatbelt does not fail on an ungranted
    // `[seat-agy] home` (#2847).
    let empty = describe_tempdir(cfg).map_err(|e| NotInstalled {
        not_installed: false,
        why: format!("version probe directory: {e}"),
    })?;
    let mut confined = cfg.clone();
    confined.home = empty.path().to_path_buf();
    confined.env.retain(|(key, _)| key != "HOME");
    confined.env.push(("HOME".into(), empty.path().into()));
    probe(&confined).map_err(|e| NotInstalled {
        not_installed: false,
        why: format!("the runtime: {e}"),
    })?
}

fn runtime<T>(f: impl std::future::Future<Output = T>) -> anyhow::Result<T> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(rt.block_on(f))
}

/// The login of `account`, checked; a missing one has `missing`'s code.
fn login_of(cfg: &Config, account: &str, missing: Option<&'static str>) -> anyhow::Result<PathBuf> {
    cfg.checked(account)
        .map_err(|e| login_error(e, account, missing))
}

/// Export and forget act on an existing binding store even after logout.
fn store_of(cfg: &Config, account: &str, missing: &'static str) -> anyhow::Result<Option<PathBuf>> {
    if cfg.account.as_deref() != Some(account) {
        return Err(refuse(
            Some(missing),
            format!("no login for the account {account}"),
        ));
    }
    // A successful native login does not itself create a binding store.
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
    // The bridge calls this at its own interval, so nothing outstays its time for long.
    expire(cfg, account);
    login_of(cfg, account, Some("no-login"))?;
    let got = runtime(crate::agy::usage::collect(cfg, account))?;
    match got {
        Ok(record) => Ok(serde_json::to_value(record)?),
        Err(s) if s.code == Some("not-signed-in") => Err(refuse(
            s.code,
            format!("the login {account} is not signed in"),
        )),
        Err(s) => Err(refuse(s.code, s.why)),
    }
}

/// Delete the transcripts of ended tasks whose time is up; nothing waits for it. As for
/// forget, the account's store is enough: the native login may be gone.
fn expire(cfg: &Config, account: &str) {
    if cfg.account.as_deref() != Some(account) {
        return;
    }
    let gone = match (&cfg.kept.unsure, cfg.logins.checked(account)) {
        (_, Err(LoginError::Missing(_))) => return,
        (Some(why), _) => Err(io::Error::other(why.clone())),
        (None, Err(e)) => Err(io::Error::other(e.to_string())),
        (None, Ok(login)) => session::expire(&login, cfg.keep_transcripts(), chrono::Utc::now()),
    };
    if let Err(e) = gone {
        tracing::warn!("deleting the old transcripts: {e}");
    }
}

/// A time in its largest whole unit, as the host file has it.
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
    let tag = session::import(&login, &b, &bytes, level, from, version, model)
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

/// The binding's directory, made ready: cap is given it before the run, along with the
/// native login files outside `dir` that the run has to read.
fn where_(cfg: &Config, account: &str, b: &Binding) -> anyhow::Result<Value> {
    expire(cfg, account);
    let login = login_of(cfg, account, Some("no-login"))?;
    let unusable = |e| refuse(None, format!("the binding's directory: {e}"));
    // A busy binding is refused before the CLI is asked for its version.
    let claim = session::claim(&login, b).map_err(unusable)?;
    let token = runtime(crate::agy::auth::active(cfg))?.map_err(|e| refuse(None, e.why))?;
    if token.is_none() {
        // A signed-out turn cannot start, so say it before cap does (#2806).
        // Leave no link to a stale token behind.
        if let Some(dir) = claim.held()
            && let Err(e) = session::link_login(&cfg.home, dir, None)
        {
            tracing::warn!("unlinking the binding's login: {e}");
        }
        return Err(refuse(
            Some("no-login"),
            format!("the login of {account} is not signed in"),
        ));
    }
    let dir = claim.make().and_then(session::ready).map_err(unusable)?;
    let files = session::link_login(&cfg.home, &dir, token)
        .map_err(|e| refuse(None, format!("binding login: {e}")))?;
    session::settle(&login, b, &dir);
    session::carry_forgotten(&login, b, &dir);
    session::carry_settings(&dir, &cfg.logins.root);
    let login_files: Vec<String> = files
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    Ok(json!({
        "dir": dir.to_string_lossy(),
        "login_files": login_files,
    }))
}

fn forget(cfg: &Config, account: &str, b: &Binding) -> anyhow::Result<Value> {
    let forgotten = match store_of(cfg, account, "no-login")? {
        Some(login) => {
            let forgotten = session::forget(&login, b, chrono::Utc::now())
                .map_err(|e| refuse(None, format!("forgetting: {e}")))?;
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
        Some(why) => Check::warn("cli", why, "install Agy, or set program"),
    });
    out.push(if cfg.account.is_some() {
        Check::ok("login-dir", "one native login per OS user")
    } else {
        Check::warn(
            "login-dir",
            "no account selected",
            "set account in [seat-agy]",
        )
    });
    let native = cfg.home.join(crate::agy::auth::NATIVE);
    out.push(match crate::agy::auth::check_dirs(&native) {
        Ok(()) if crate::agy::auth::safe_login(&native) => {
            if crate::agy::auth::may_be_signed_in(&native) {
                Check::ok("logins", "the logins' directory is there")
            } else {
                Check::warn(
                    "logins",
                    "the native login is not signed in",
                    "seat-agy login",
                )
            }
        }
        Ok(()) => Check::fail(
            "logins",
            "the native login is unsafe",
            "check permissions, ownership and symlinks in the native login",
        ),
        Err(LoginError::Missing(_)) => Check::warn("logins", "no login yet", "seat-agy login"),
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

/// Why the directory of all bindings cannot be trusted. One that is not there yet is
/// made by the first command that needs it.
fn unsafe_root(root: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    // With a trailing `/` the look would follow a link.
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

/// What interrupted commands left in the bindings of the selected account.
fn left_behind(cfg: &Config) -> Vec<Check> {
    let Some(account) = &cfg.account else {
        return Vec::new();
    };
    // The look of the commands themselves, which refuse a link here.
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
            "if no forget is running, save what you need from it and remove it",
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::adaptor::frame::{self, Frame};
    use hgl_ai_kit::command::{Command as _, WithValue};

    fn ctx(args: &[&str], request: Option<Value>, host_file: Option<PathBuf>, home: &Path) -> Ctx {
        Ctx {
            json: true,
            args: args.iter().map(|s| s.to_string()).collect(),
            request,
            host_file,
            env: [("HOME".into(), home.into())].into(),
        }
    }

    fn call(args: &[&str], input: &[u8]) -> (i32, Vec<Value>, String) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = frame::main::<SeatAgy>(
            &args,
            Box::new(io::Cursor::new(input.to_vec())),
            &mut out,
            &mut err,
        );
        let lines = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (code, lines, String::from_utf8(err).unwrap())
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
        Config::resolve(
            &crate::agy::Settings {
                account: Some("agy-a".into()),
                logins: Some(root.join("logins").to_string_lossy().into_owned()),
                program: Some("/nonexistent/agy".into()),
                host: Some("h".into()),
                ..Default::default()
            },
            &Ctx {
                env: [("HOME".into(), root.into())].into(),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn code(e: &anyhow::Error) -> Value {
        e.downcast_ref::<WithValue>().unwrap().value["code"].clone()
    }

    #[test]
    fn frame_wires_seat_agy_for_run_login_usage_accepts_and_where() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        std::fs::write(
            &host,
            format!(
                "[seat-agy]\nhome = \"{}\"\nlogins = \"{}\"\nprogram = \"{}\"\n",
                home.display(),
                home.join("logins").display(),
                home.join("no-agy").display()
            ),
        )
        .unwrap();
        let host_s = host.to_str().unwrap();

        let (code, lines, _) = call(&["--host-file", host_s, "run", "--model", "m"], b"prompt");
        assert_eq!((code, lines.len()), (1, 1));
        assert_eq!(lines[0]["ended"]["kind"], "cannot-start");
        assert!(
            lines[0]["ended"]["why"]
                .as_str()
                .unwrap()
                .contains("--account")
        );

        let req = home.join("login.json");
        std::fs::write(&req, r#"{"account":"agy-a","by":"device"}"#).unwrap();
        let (code, lines, _) = call(
            &[
                "login",
                "--request",
                req.to_str().unwrap(),
                "--host-file",
                host_s,
            ],
            b"",
        );
        assert_eq!(
            (code, lines[0]["code"].clone()),
            (1, json!("not-available"))
        );

        let (code, lines, _) = call(&["--host-file", host_s, "usage", "--account", "agy-a"], b"");
        assert_eq!((code, lines[0]["code"].clone()), (1, json!("no-login")));

        let tags = json!({"runtime": "agy", "runtime_version": "2.1.0",
                          "model": "gemini-4-neon", "account": "agy-a"});
        let accepts_req = json!({"tags": tags, "account": "agy-b", "model": "gemini-4-neon"});
        let done = Frame::<SeatAgy>::default()
            .run(&ctx(
                &["accepts"],
                Some(accepts_req),
                Some(host.clone()),
                &home,
            ))
            .unwrap();
        assert_eq!(done.value, json!({"levels": ["task-only"]}));
    }

    /// #4801: where and forget refuse a control seat that has a repo and an issue (that is
    /// a topic sent with the wrong kind), and name the login that is missing.
    #[test]
    fn where_and_forget_refuse_a_control_seat_with_a_topic() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let cfg = cfg(&home);
        hgl_ai_kit::adaptor::login::private_dir(&cfg.home.join(crate::agy::auth::NATIVE)).unwrap();
        let host = home.join("host.toml");
        std::fs::write(
            &host,
            format!(
                "[seat-agy]\naccount = \"agy-a\"\nhome = \"{}\"\nlogins = \"{}\"\nprogram = \"/nonexistent/agy\"\n",
                home.display(),
                home.join("logins").display()
            ),
        )
        .unwrap();
        let control = json!({"account": "agy-a",
                             "binding": binding(json!({"kind": "control", "name": "triage",
                                                       "repo": "demo", "issue": 12}))});
        for verb in ["where", "forget"] {
            let e = Frame::<SeatAgy>::default()
                .run(&ctx(
                    &[verb],
                    Some(control.clone()),
                    Some(host.clone()),
                    &home,
                ))
                .unwrap_err();
            let v = &e.downcast_ref::<WithValue>().unwrap().value;
            assert!(
                v["error"].as_str().unwrap().contains("a control seat"),
                "{v}"
            );
        }
        let b = worker_binding();
        // #2806: signed out, there is nothing to prepare.
        let e = where_(&cfg, "agy-a", &b).unwrap_err();
        assert_eq!(code(&e), "no-login");
        assert_eq!(e.to_string(), "the login of agy-a is not signed in");
        assert_eq!(
            forget(&cfg, "agy-a", &b).unwrap(),
            json!({"forgotten": false})
        );
        let login = cfg.checked("agy-a").unwrap();
        drop(session::prepare(&login, &b).unwrap());
        assert!(login.join("sessions/worker.impl.demo.12.2").is_dir());
        assert_eq!(
            forget(&cfg, "agy-a", &b).unwrap(),
            json!({"forgotten": true})
        );
        assert_eq!(
            forget(&cfg, "agy-a", &b).unwrap(),
            json!({"forgotten": false})
        );
        assert_eq!(code(&where_(&cfg, "agy-b", &b).unwrap_err()), "no-login");
        assert_eq!(code(&forget(&cfg, "agy-b", &b).unwrap_err()), "no-login");
    }

    /// The missing program shows that the CLI is not asked for its version first.
    #[test]
    fn where_refuses_a_busy_binding_before_it_starts_the_cli() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        let native = cfg.home.join(crate::agy::auth::NATIVE);
        hgl_ai_kit::adaptor::login::private_dir(&native).unwrap();
        let token = native.join(crate::agy::auth::UNIFIED);
        std::fs::write(&token, "fixture").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let b = worker_binding();
        let login = cfg.checked("agy-a").unwrap();
        let held = session::prepare(&login, &b).unwrap();
        let busy = where_(&cfg, "agy-a", &b).unwrap_err().to_string();
        assert!(busy.contains("in use by another command"), "{busy}");
        drop(held);
        let e = where_(&cfg, "agy-a", &b).unwrap_err().to_string();
        assert!(e.contains("not installed"), "{e}");
    }

    #[test]
    fn a_login_with_no_credentials_is_not_signed_in() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        assert_eq!(code(&usage_of(&cfg, "agy-a").unwrap_err()), "no-login");
        hgl_ai_kit::adaptor::login::private_dir(&cfg.home.join(crate::agy::auth::NATIVE)).unwrap();
        let e = usage_of(&cfg, "agy-a").unwrap_err();
        assert_eq!(code(&e), "not-signed-in");
        assert_eq!(e.to_string(), "the login agy-a is not signed in");
    }

    #[test]
    fn import_refuses_another_runtime_and_a_bundle_that_is_not_there() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        hgl_ai_kit::adaptor::login::private_dir(&cfg.home.join(crate::agy::auth::NATIVE)).unwrap();
        let mut req = json!({"account": "agy-a", "binding": worker(), "level": "replay",
            "in": d.path().join("none").to_string_lossy(),
            "tags": {"runtime": "codex", "runtime_version": "1", "model": "gpt-5",
                     "account": "codex-a"}});
        assert_eq!(code(&import(&cfg, &req).unwrap_err()), "not-accepted");
        req["tags"]["runtime"] = "agy".into();
        assert_eq!(code(&import(&cfg, &req).unwrap_err()), "bad-bundle");
    }

    /// #2816: `read_bundle` refuses FIFOs, symlinks and directories immediately.
    #[test]
    fn read_bundle_refuses_fifo_symlink_and_directory() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        hgl_ai_kit::adaptor::login::private_dir(&cfg.home.join(crate::agy::auth::NATIVE)).unwrap();
        let regular = d.path().join("bundle.bin");
        std::fs::write(&regular, b"C1\ndata").unwrap();
        assert_eq!(read_bundle(&regular).unwrap(), b"C1\ndata");

        let fifo = d.path().join("bundle.fifo");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: the name is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let link = d.path().join("bundle.link");
        std::os::unix::fs::symlink(&regular, &link).unwrap();
        for bad in [fifo.as_path(), link.as_path(), d.path()] {
            assert!(read_bundle(bad).is_err(), "{}", bad.display());
            let req = json!({
                "account": "agy-a",
                "binding": worker(),
                "level": "full",
                "in": bad.to_string_lossy(),
                "tags": {
                    "runtime": "agy",
                    "runtime_version": "1.6.1",
                    "model": "gemini-4-neon",
                    "account": "agy-a"
                }
            });
            let err = import(&cfg, &req).unwrap_err();
            assert_eq!(code(&err), "bad-bundle", "{}", bad.display());
        }
    }

    /// #2816: `health` runs `auth::safe_login` when the native login directory exists.
    #[test]
    fn health_checks_validate_native_login_safety() {
        use hgl_ai_kit::way::Level as CheckLevel;
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        let native = cfg.home.join(crate::agy::auth::NATIVE);
        let login_level = || {
            checks(Ok(cfg.clone()))
                .into_iter()
                .find(|c| c.name == "logins")
                .unwrap()
                .level
        };
        assert_eq!(login_level(), CheckLevel::Warn);

        // Safe, and signed out.
        hgl_ai_kit::adaptor::login::private_dir(&native).unwrap();
        assert_eq!(login_level(), CheckLevel::Warn);

        let token = native.join(crate::agy::auth::LEGACY);
        std::fs::write(&token, "fixture").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(login_level(), CheckLevel::Ok);

        // Unsafe token permissions fail the check.
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(login_level(), CheckLevel::Fail);
        std::fs::remove_file(&token).unwrap();

        // A foreign token symlink fails the check.
        let outside = d.path().join("outside");
        std::fs::write(&outside, "secret").unwrap();
        symlink(&outside, &token).unwrap();
        assert_eq!(login_level(), CheckLevel::Fail);
        std::fs::remove_file(&token).unwrap();

        // Unsafe directory permissions fail the check.
        std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(login_level(), CheckLevel::Fail);
        std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(login_level(), CheckLevel::Warn);
    }

    /// The check `name` of `cfg`'s health, if it is there.
    fn check(cfg: &Config, name: &str) -> Option<Check> {
        checks(Ok(cfg.clone())).into_iter().find(|c| c.name == name)
    }

    fn put(file: &Path, text: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(file, text).unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// #5472: the token counts in the layout that a CLI would read, with no CLI started.
    #[test]
    fn health_warns_of_a_signed_out_native_login() {
        use crate::agy::auth::{LEGACY, NATIVE, SIDECAR, UNIFIED};
        use hgl_ai_kit::way::Level as CheckLevel;
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        let native = cfg.home.join(NATIVE);
        hgl_ai_kit::adaptor::login::private_dir(&native).unwrap();
        let signed_out = || {
            let c = check(&cfg, "logins").unwrap();
            assert_ne!(c.level, CheckLevel::Fail, "{}", c.detail);
            c.level == CheckLevel::Warn && c.detail.contains("not signed in")
        };
        assert!(signed_out());
        put(&native.join(LEGACY), " \n");
        assert!(signed_out());
        put(&native.join(LEGACY), "fixture");
        assert!(!signed_out());
        std::fs::remove_file(native.join(LEGACY)).unwrap();
        // No CLI reads the unified token without its session file.
        put(&native.join(UNIFIED), "fixture");
        assert!(signed_out());
        put(&native.join(SIDECAR), "");
        assert!(!signed_out());
    }

    #[test]
    fn health_refuses_an_unsafe_logins_root() {
        use hgl_ai_kit::way::Level as CheckLevel;
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let d = tempfile::tempdir().unwrap();
        let mut cfg = cfg(d.path());
        let root = cfg.logins.root.clone();
        let bad = |cfg: &Config, why: &str| {
            let c = check(cfg, "logins-root").unwrap();
            assert_eq!(c.level, CheckLevel::Fail);
            assert!(c.detail.contains(why), "{}", c.detail);
        };
        // Not there yet, and health does not make it.
        assert_eq!(check(&cfg, "logins-root"), None);
        assert!(!root.exists());

        std::fs::write(&root, "").unwrap();
        bad(&cfg, "not a directory");
        std::fs::remove_file(&root).unwrap();

        let elsewhere = d.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        for to in [elsewhere, d.path().join("dangling")] {
            symlink(to, &root).unwrap();
            bad(&cfg, "symlink");
            cfg.logins.root = format!("{}/", root.display()).into();
            bad(&cfg, "symlink");
            cfg.logins.root = root.clone();
            std::fs::remove_file(&root).unwrap();
        }

        std::fs::create_dir(&root).unwrap();
        for (mode, safe) in [(0o700, true), (0o770, false), (0o702, false)] {
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode)).unwrap();
            if safe {
                assert_eq!(check(&cfg, "logins-root"), None);
            } else {
                bad(&cfg, &format!("{mode:04o}"));
            }
        }

        // No other user's directory, where this test can see one.
        use std::os::unix::fs::MetadataExt as _;
        let top = Path::new("/");
        // SAFETY: geteuid has no preconditions.
        if top.symlink_metadata().unwrap().uid() != unsafe { libc::geteuid() } {
            cfg.logins.root = top.into();
            bad(&cfg, "another user");
        }
    }

    /// The whole of health, with a setting that any other command would keep.
    #[test]
    fn health_writes_nothing_to_the_logins_root() {
        use hgl_ai_kit::way::Level as CheckLevel;
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let root = home.join("logins");
        let host = home.join("host.toml");
        let text = format!(
            "[seat-agy]\naccount = \"agy-a\"\nlogins = \"{}\"\nkeep_transcripts = \"3d\"\n",
            root.display()
        );
        std::fs::write(&host, &text).unwrap();
        let ctx = Ctx {
            env: [("HOME".into(), home.clone().into())].into(),
            host_file: Some(host),
            ..Default::default()
        };
        let health = |name: &str| {
            let mut all = Frame::<SeatAgy>::default().checks(&ctx).into_iter();
            all.find(|c| c.name == name)
        };
        let settings = health("settings").unwrap();
        assert_eq!(settings.level, CheckLevel::Ok);
        assert!(settings.detail.contains("usage_timeout 120s"));
        assert!(settings.detail.contains("login_timeout 900s"));
        assert!(settings.detail.contains("keep_transcripts 3d"));
        assert_eq!(health("transcripts"), None);
        assert_eq!(health("logins-root"), None);
        assert!(!root.exists());

        // Bad usage_timeout or login_timeout warns while showing the times in force.
        let bad_host = format!(
            "[seat-agy]\naccount = \"agy-a\"\nlogins = \"{}\"\nusage_timeout = \"0s\"\nlogin_timeout = \"soon\"\n",
            root.display()
        );
        std::fs::write(ctx.host_file.as_ref().unwrap(), bad_host).unwrap();
        let settings = health("settings").unwrap();
        assert_eq!(settings.level, CheckLevel::Warn);
        assert!(
            settings
                .detail
                .contains("usage_timeout: not a positive duration")
        );
        assert!(settings.detail.contains("login_timeout: not a duration"));
        assert!(settings.detail.contains("usage_timeout 120s"));
        assert!(settings.detail.contains("login_timeout 900s"));
        assert!(!root.exists());
        std::fs::write(ctx.host_file.as_ref().unwrap(), &text).unwrap();

        let elsewhere = home.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
        assert_eq!(health("logins-root").unwrap().level, CheckLevel::Fail);
        assert_eq!(elsewhere.read_dir().unwrap().count(), 0);

        // What would keep the next command from keeping the setting is still told.
        std::fs::remove_file(&root).unwrap();
        hgl_ai_kit::adaptor::login::private_dir(&root.join(kept::FILE)).unwrap();
        assert_eq!(health("transcripts").unwrap().level, CheckLevel::Warn);
        assert_eq!(root.read_dir().unwrap().count(), 1);
    }

    /// A link in the place of the account's directory is refused, as by the commands.
    #[test]
    fn health_refuses_a_redirected_account_directory() {
        use hgl_ai_kit::adaptor::login::private_dir;
        use hgl_ai_kit::way::Level as CheckLevel;
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        private_dir(&cfg.logins.root).unwrap();
        let elsewhere = d.path().join("elsewhere");
        private_dir(&elsewhere).unwrap();
        for to in [elsewhere, d.path().join("dangling")] {
            let login = cfg.logins.dir("agy-a");
            std::os::unix::fs::symlink(to, &login).unwrap();
            assert_eq!(check(&cfg, "bindings").unwrap().level, CheckLevel::Fail);
            std::fs::remove_file(&login).unwrap();
        }
        assert_eq!(check(&cfg, "bindings"), None);
    }

    #[test]
    fn health_warns_of_what_interrupted_commands_left() {
        use hgl_ai_kit::adaptor::login::private_dir;
        use hgl_ai_kit::way::Level as CheckLevel;
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        let clean = || {
            for name in ["logins-root", "bindings", "imports", "ending"] {
                assert_eq!(check(&cfg, name), None);
            }
        };
        clean();
        let sessions = cfg.logins.dir("agy-a").join("sessions");
        let work = sessions.join("worker.impl.demo.12.2/.hgl-import");
        private_dir(&sessions.join("worker.impl.demo.12.3")).unwrap();
        private_dir(&sessions.join(".ended/worker.impl.demo.12.1.x")).unwrap();
        private_dir(&sessions.join(".ending")).unwrap();
        // The rest of an import that was committed blocks nothing.
        private_dir(&work).unwrap();
        clean();

        put(&work.join("pending"), "");
        let c = check(&cfg, "imports").unwrap();
        assert_eq!(c.level, CheckLevel::Warn);
        assert!(c.detail.contains("worker.impl.demo.12.2"), "{}", c.detail);
        assert!(!c.detail.contains("worker.impl.demo.12.3"), "{}", c.detail);
        assert!(c.fix.unwrap().contains("retry the import"));
        assert_eq!(check(&cfg, "ending"), None);
        // Health only looks.
        assert!(work.join("pending").exists());
        assert!(!sessions.join(".locks").exists());
        std::fs::remove_dir_all(&work).unwrap();
        clean();

        let left = sessions.join(".ending/worker.impl.demo.12.1.x");
        private_dir(&left).unwrap();
        let c = check(&cfg, "ending").unwrap();
        assert_eq!(c.level, CheckLevel::Warn);
        assert!(c.fix.is_some());
        assert_eq!(check(&cfg, "imports"), None);
        assert!(left.exists());

        // A turn took the permissions of a binding with no import: no stuck one.
        use std::os::unix::fs::PermissionsExt as _;
        let closed = sessions.join("worker.impl.demo.12.3");
        let set = |mode| {
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set(0o000);
        let imports = check(&cfg, "imports");
        set(0o700);
        assert_eq!(imports, None);

        // A redirected directory of bindings is not followed.
        std::fs::rename(&sessions, d.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(d.path().join("moved"), &sessions).unwrap();
        assert_eq!(check(&cfg, "bindings").unwrap().level, CheckLevel::Warn);
    }

    /// #2847: `describe` probes the CLI with a disposable empty HOME rather than `cfg.home`.
    #[test]
    fn describe_uses_an_empty_disposable_home() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let unreadable = root.join("unreadable");
        std::fs::create_dir(&unreadable).unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut cfg = cfg(&unreadable);
        cfg.env.push(("TMPDIR".into(), root.clone().into()));
        let mut seen_home = None;
        let result = version_with(&cfg, |confined| {
            assert_ne!(confined.home, cfg.home);
            assert!(confined.home.starts_with(&root));
            assert_eq!(std::fs::read_dir(&confined.home).unwrap().count(), 0);
            let homes: Vec<_> = confined
                .env
                .iter()
                .filter(|(k, _)| k == "HOME")
                .map(|(_, v)| PathBuf::from(v))
                .collect();
            assert_eq!(homes, vec![confined.home.clone()]);
            seen_home = Some(confined.home.clone());
            Ok(Ok("1.6.4".into()))
        });
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(result.unwrap(), "1.6.4");
        assert!(!seen_home.unwrap().exists());

        let missing = version_with(&cfg, |_| {
            Ok(Err(NotInstalled {
                not_installed: true,
                why: "the CLI is not installed".into(),
            }))
        })
        .unwrap_err();
        assert!(missing.not_installed);
    }

    #[test]
    fn health_accepts_valid_max_prompt_and_fails_invalid() {
        use hgl_ai_kit::way::Level as CheckLevel;
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let ctx = Ctx {
            env: [("HOME".into(), home.into())].into(),
            host_file: Some(host.clone()),
            ..Default::default()
        };
        let settings = || {
            Frame::<SeatAgy>::default()
                .checks(&ctx)
                .into_iter()
                .find(|c| c.name == "settings")
                .unwrap()
        };

        std::fs::write(&host, "[seat-agy]\nmax_prompt = 120000\n").unwrap();
        assert_eq!(settings().level, CheckLevel::Ok);

        for bad in ["0", "16777217", "-1", "\"160k\""] {
            std::fs::write(&host, format!("[seat-agy]\nmax_prompt = {bad}\n")).unwrap();
            let check = settings();
            assert_eq!(check.level, CheckLevel::Fail, "{bad}: {}", check.detail);
        }
    }
}
