//! The nine seat commands and health. The kit writes every line and final result.

use std::ffi::OsStr;
use std::io::{self, BufRead, Read as _, Write};
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use hgl_ai_kit::command::{self, Command, Ctx, Done, WithValue};
use hgl_ai_kit::way::Check;
use serde_json::{Value, json};

use crate::agy::session::{self, Level};
use crate::agy::{Config, RUNTIME, UNIT, login, run};
use crate::cli::{MAX_CODE, Paste};
use hgl_ai_kit::adaptor::binding::{Binding, account_ok, model_ok};
use hgl_ai_kit::adaptor::login::LoginError;
use hgl_ai_kit::adaptor::proc;

/// The levels of a handover that this adaptor's own tests prove on the real CLI, each
/// for a pair of models: none until #2450 probes them.
pub const PROVEN: &[(&str, &str, &str)] = &[];

pub const VERBS: &[&str] = &[
    "describe", "login", "run", "usage", "export", "accepts", "import", "where", "forget",
];

#[derive(Default)]
pub struct SeatAgy<'a> {
    paste: Option<&'a Paste>,
    #[cfg(feature = "integration")]
    stand_in: Option<crate::agy::Settings>,
}

impl<'a> SeatAgy<'a> {
    pub(crate) fn with_paste(paste: &'a Paste) -> Self {
        Self {
            paste: Some(paste),
            #[cfg(feature = "integration")]
            stand_in: None,
        }
    }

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
            ..Default::default()
        }
    }

    fn config(&self, ctx: &Ctx) -> anyhow::Result<Config> {
        self.config_by(ctx, Config::load)
    }

    fn config_by(
        &self,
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
        let host = match &ctx.host_file {
            Some(p) => p.clone(),
            None => hgl_ai_kit::settings::host_file_from(|k| ctx.env.get(OsStr::new(k)).cloned())?,
        };
        load(&host, ctx)
    }
}

impl Command for SeatAgy<'_> {
    fn unit(&self) -> &str {
        UNIT
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        checks(self.config_by(ctx, Config::look))
    }

    fn words(&self, id: &str) -> Vec<String> {
        id.strip_prefix("cmd.seat.")
            .and_then(|s| s.strip_suffix(".v1"))
            .filter(|verb| VERBS.contains(verb))
            .map(String::from)
            .into_iter()
            .collect()
    }

    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        self.run_with_io(ctx, &mut io::empty(), &mut io::sink())
    }

    fn run_with_io(
        &self,
        ctx: &Ctx,
        stdin: &mut dyn BufRead,
        out: &mut dyn Write,
    ) -> anyhow::Result<Done> {
        let verb = ctx.args.first().map(String::as_str);
        if verb == Some("run") {
            return self.turn(ctx, stdin, out);
        }
        usage(ctx).map_err(|why| invalid(verb, why))?;
        let req = ctx.request.as_ref().unwrap_or(&Value::Null);
        let cfg = self.config(ctx)?;
        let value = match verb {
            Some("login") => self.sign_in(&cfg, req, stdin, out)?,
            Some("describe") => describe(&cfg)?,
            Some("usage") => match usage_account(&ctx.args[1..]) {
                Some(account) => usage_of(&cfg, account)?,
                None => return Err(refuse(None, USAGE_USAGE)),
            },
            Some("export") => export(&cfg, req)?,
            Some("accepts") => accepts(req)?,
            Some("import") => import(&cfg, req)?,
            Some("where") => where_(&cfg, req)?,
            Some("forget") => forget(&cfg, req)?,
            _ => return Err(invalid(verb, "no command".into())),
        };
        Ok(done(value))
    }
}

fn done(value: Value) -> Done {
    let text = value.to_string();
    Done::new(value, text)
}

/// Run and usage have no exit 2. A run always returns its final result.
pub(crate) fn invalid(verb: Option<&str>, why: String) -> anyhow::Error {
    match verb {
        Some("run") => cannot_start(format!("{why}\n{}", run::USAGE)),
        Some("usage") => refuse(None, why),
        _ => command::Usage(format!("{why}\nusage: {UNIT} {}|health", VERBS.join("|"))).into(),
    }
}

fn cannot_start(why: String) -> anyhow::Error {
    let mut value = run::cannot_start(&why);
    // run.v1 bounds error, while ended.why and stderr keep the full diagnostic.
    value["error"] = crate::agy::run_error(&why).into();
    WithValue::new(anyhow!(why), value).into()
}

impl SeatAgy<'_> {
    fn turn(
        &self,
        ctx: &Ctx,
        stdin: &mut dyn BufRead,
        out: &mut dyn Write,
    ) -> anyhow::Result<Done> {
        if ctx.request.is_some() {
            return Err(invalid(Some("run"), "run takes no request".into()));
        }
        let args = run::Args::parse(&ctx.args[1..]).map_err(|e| invalid(Some("run"), e.0))?;
        let cfg = self
            .config(ctx)
            .map_err(|e| cannot_start(format!("{e:#}")))?;
        let ready = runtime(run::check(&cfg, &args))
            .map_err(|e| cannot_start(format!("the runtime: {e}")))?
            .map_err(cannot_start)?;
        let prompt = run::read_prompt(stdin, cfg.max_prompt).map_err(cannot_start)?;

        // Finish the run and reap its process tree even after a reader goes away.
        let mut written = Ok(());
        let (success, value) = runtime(run::run(&cfg, &ready, &prompt, |v| {
            if written.is_ok() {
                written = command::write_line(out, v);
            }
        }))
        .map_err(|e| cannot_start(format!("the runtime: {e}")))?;
        written?;
        if success {
            Ok(done(value))
        } else {
            Err(WithValue::new(anyhow!("run failed"), value).into())
        }
    }

    fn sign_in(
        &self,
        cfg: &Config,
        req: &Value,
        stdin: &mut dyn BufRead,
        out: &mut dyn Write,
    ) -> anyhow::Result<Value> {
        let account = str_of(req, "account");
        let by = str_of(req, "by");
        let written = std::cell::RefCell::new(Ok(()));
        let shown = |v: &Value| *written.borrow_mut() = command::write_line(out, v);
        let pasted = async {
            if written.borrow().is_err() {
                return None;
            }
            if let Some(paste) = self.paste {
                paste.prepare().await;
            }
            let mut code = String::new();
            let n = stdin.take(MAX_CODE + 1).read_line(&mut code).ok()?;
            (n > 0 && n <= MAX_CODE as usize).then_some(code)
        };
        let signed = runtime(async {
            let give_up = login::deadline(cfg);
            login::login(cfg, account, by, give_up, shown, pasted).await
        })?;
        written.into_inner()?;
        signed.map_err(|f| refuse(f.code, f.error))
    }
}

/// A refusal with its value: `{error, code?}`.
fn refuse(code: Option<&str>, error: impl Into<String>) -> anyhow::Error {
    let error = error.into();
    let mut v = json!({ "error": error });
    if let Some(c) = code {
        v["code"] = c.into();
    }
    WithValue::new(anyhow!(error), v).into()
}

const USAGE_USAGE: &str = "usage: seat-agy usage --account NAME --json";

/// The account of `usage --account NAME` (or `--account=NAME`), and nothing else.
pub fn usage_account(rest: &[String]) -> Option<&str> {
    let account = match rest {
        [flag, account] if flag == "--account" => account.as_str(),
        [one] => one.strip_prefix("--account=")?,
        _ => return None,
    };
    account_ok(account).then_some(account)
}

/// Whether the arguments and the request are this command's; `Err` is a usage error.
pub fn usage(ctx: &Ctx) -> Result<(), String> {
    let verb = ctx.args.first().map(String::as_str).unwrap_or("");
    let rest = &ctx.args[ctx.args.len().min(1)..];
    let needs_request = matches!(
        verb,
        "login" | "export" | "accepts" | "import" | "where" | "forget"
    );
    match verb {
        "describe" | "health" => {
            if !rest.is_empty() || ctx.request.is_some() {
                return Err(format!("{verb} takes --json alone"));
            }
            return Ok(());
        }
        "usage" => {
            if ctx.request.is_some() {
                return Err("usage takes --account NAME, not a request".into());
            }
            return match usage_account(rest) {
                Some(_) => Ok(()),
                None => Err(USAGE_USAGE.into()),
            };
        }
        _ if needs_request => {}
        _ => return Err(format!("not a command: {verb}")),
    }
    if !rest.is_empty() {
        return Err(format!(
            "{verb} takes --request FILE --json: {}",
            rest.join(" ")
        ));
    }
    let req = ctx
        .request
        .as_ref()
        .ok_or_else(|| format!("{verb} needs --request FILE"))?;
    if !req.is_object() {
        return Err("the request is not an object".into());
    }
    let text = |k: &str| req.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let account = || {
        text("account")
            .filter(|a| account_ok(a))
            .map(|_| ())
            .ok_or("the request names no account".to_string())
    };
    let binding = || {
        let b = req.get("binding").ok_or("the request names no binding")?;
        if b.get("seat").is_some_and(Value::is_object) && b.get("number").is_some_and(Value::is_u64)
        {
            Ok(())
        } else {
            Err("the request's binding is not a seat and a number".to_string())
        }
    };
    let tags = || {
        let t = req.get("tags").ok_or("the request has no tags")?;
        let all = ["runtime", "runtime_version", "model", "account"]
            .iter()
            .all(|k| {
                t.get(k)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            });
        if all {
            Ok(())
        } else {
            Err("the tags need runtime, runtime_version, model and account".to_string())
        }
    };
    let need = |k: &str| {
        text(k)
            .map(|_| ())
            .ok_or_else(|| format!("the request has no {k}"))
    };
    match verb {
        "login" => login::request(req).map(|_| ()),
        "export" => {
            account()?;
            binding()?;
            need("session")?;
            need("out")
        }
        "accepts" => {
            account()?;
            tags()?;
            need("model")
        }
        "import" => {
            account()?;
            binding()?;
            tags()?;
            need("in")?;
            // `model` may be left out (the tags' model); one that is there is a string.
            if req.get("model").is_some_and(|m| !m.is_string()) {
                return Err("the request's model is not a model's name".into());
            }
            match text("level") {
                Some("full" | "replay") => Ok(()),
                _ => Err("the request's level is not full or replay".into()),
            }
        }
        _ => {
            account()?;
            binding()
        }
    }
}

/// The capability data, whole (item 14 of the #2416 ruling): a login directory that is
/// available names its variable, and each proven level its pair of models.
pub fn describe_value(version: Option<&str>, proven: &[(&str, &str, &str)]) -> Value {
    let proven: Vec<Value> = proven
        .iter()
        .map(|(level, from, to)| json!({"level": level, "from": from, "to": to}))
        .collect();
    let mut v = json!({
        "runtime": RUNTIME,
        "login_dir":{"available":false},
        "proven": proven,
        "fork": false,
    });
    if let Some(version) = version {
        v["version"] = version.into();
    }
    v
}

fn describe(cfg: &Config) -> anyhow::Result<Value> {
    describe_with(cfg, |confined| {
        runtime(async { crate::agy::version(confined).await })
    })
}

fn describe_tempdir(cfg: &Config) -> io::Result<tempfile::TempDir> {
    if let Some((_, dir)) = cfg.env.iter().find(|(k, v)| k == "TMPDIR" && !v.is_empty()) {
        return tempfile::tempdir_in(dir);
    }
    tempfile::tempdir()
}

fn describe_with(
    cfg: &Config,
    probe: impl FnOnce(&Config) -> anyhow::Result<Result<String, crate::agy::NoVersion>>,
) -> anyhow::Result<Value> {
    // Run with a disposable empty HOME so Seatbelt does not fail on an ungranted
    // `[seat-agy] home` (#2847).
    let empty =
        describe_tempdir(cfg).map_err(|e| refuse(None, format!("version probe directory: {e}")))?;
    let mut confined = cfg.clone();
    confined.home = empty.path().to_path_buf();
    confined.env.retain(|(key, _)| key != "HOME");
    confined.env.push(("HOME".into(), empty.path().into()));
    let version = probe(&confined)?;
    let version = version.map_err(|e| {
        // `not-installed` only where it is so; any other failure has no code.
        refuse(e.not_installed.then_some("not-installed"), e.why)
    })?;
    Ok(describe_value(Some(&version), PROVEN))
}

fn runtime<T>(f: impl std::future::Future<Output = T>) -> anyhow::Result<T> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(rt.block_on(f))
}

/// The login of `account`, checked; a missing one has `missing`'s code.
fn login_of(cfg: &Config, account: &str, missing: Option<&str>) -> anyhow::Result<PathBuf> {
    cfg.checked(account)
        .map_err(|e| login_error(e, account, missing))
}

/// Export and forget act on an existing binding store even after logout.
fn store_of(cfg: &Config, account: &str, missing: &str) -> anyhow::Result<Option<PathBuf>> {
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

fn login_error(e: LoginError, account: &str, missing: Option<&str>) -> anyhow::Error {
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

/// The tags of a bundle as the contracts allow them; `Err` says what is wrong.
fn tags_ok(t: &Value) -> Result<(), String> {
    let runtime = t["runtime"].as_str().unwrap_or_default();
    if !matches!(runtime, "claude" | "codex" | "agy" | "kimi") {
        return Err(format!("the tags' runtime {runtime} is not one"));
    }
    if !model_ok(t["model"].as_str().unwrap_or_default()) {
        return Err("the tags' model is not a model's name".into());
    }
    if !account_ok(t["account"].as_str().unwrap_or_default()) {
        return Err("the tags' account is not an account's name".into());
    }
    Ok(())
}

/// `task-only` alone, until #2450's probes prove `full` or `replay` on the real CLI;
/// the bridge never tries a level that is not named.
fn accepts(req: &Value) -> anyhow::Result<Value> {
    tags_ok(&req["tags"]).map_err(|e| refuse(Some("bad-tags"), e))?;
    let model = str_of(req, "model");
    if !model_ok(model) {
        return Err(refuse(Some("bad-tags"), "the model is not a model's name"));
    }
    let mut levels: Vec<&str> = PROVEN
        .iter()
        .filter(|(level, from, to)| {
            req["tags"]["runtime"] == RUNTIME
                && req["tags"]["model"] == *from
                && model == *to
                && matches!(*level, "full" | "replay")
        })
        .map(|(level, _, _)| *level)
        .collect();
    levels.dedup();
    levels.push("task-only");
    Ok(json!({ "levels": levels }))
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

/// The binding's directory, made ready: cap is given it before the run.
fn where_(cfg: &Config, req: &Value) -> anyhow::Result<Value> {
    let b = binding_of(req)?;
    let account = str_of(req, "account");
    expire(cfg, account);
    let login = login_of(cfg, account, Some("no-login"))?;
    let unusable = |e| refuse(None, format!("the binding's directory: {e}"));
    // A busy binding is refused before the CLI is asked for its version.
    let claim = session::claim(&login, &b).map_err(unusable)?;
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
    session::link_login(&cfg.home, &dir, token)
        .map_err(|e| refuse(None, format!("binding login: {e}")))?;
    session::settle(&login, &b, &dir);
    session::carry_forgotten(&login, &b, &dir);
    session::carry_settings(&dir, &cfg.logins.root);
    Ok(json!({ "dir": dir.to_string_lossy() }))
}

fn forget(cfg: &Config, req: &Value) -> anyhow::Result<Value> {
    let b = binding_of(req)?;
    let account = str_of(req, "account");
    let forgotten = match store_of(cfg, account, "no-login")? {
        Some(login) => {
            let forgotten = session::forget(&login, &b, chrono::Utc::now())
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
        let file = cfg.logins.root.join(crate::agy::kept::FILE);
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

    fn ctx(args: &[&str], request: Option<Value>) -> Ctx {
        Ctx {
            json: true,
            args: args.iter().map(|s| s.to_string()).collect(),
            request,
            ..Ctx::default()
        }
    }

    fn binding(seat: Value) -> Value {
        json!({"seat": seat, "number": 2})
    }

    fn worker() -> Value {
        binding(json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}))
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
    fn usage_errors_are_found_before_the_command_runs() {
        assert!(usage(&ctx(&["describe"], None)).is_ok());
        assert!(usage(&ctx(&["describe", "--bogus"], None)).is_err());
        assert!(usage(&ctx(&["forget", "--bogus"], None)).is_err());
        assert!(usage(&ctx(&["usage", "--account", "agy-a"], None)).is_ok());
        assert!(usage(&ctx(&["usage", "--account=agy-a"], None)).is_ok());
        assert!(usage(&ctx(&["usage", "--account=../a"], None)).is_err());
        assert!(usage(&ctx(&["usage", "--account", "../a"], None)).is_err());
        assert!(usage(&ctx(&["usage"], None)).is_err());
        assert!(usage(&ctx(&["nope"], None)).is_err());
        let req = json!({"account": "agy-a", "binding": worker()});
        assert!(usage(&ctx(&["where"], Some(req.clone()))).is_ok());
        assert!(usage(&ctx(&["where"], None)).is_err());
        assert!(usage(&ctx(&["where"], Some(json!({"account": "agy-a"})))).is_err());
        assert!(
            usage(&ctx(&["export"], Some(req))).is_err(),
            "no session or out"
        );
        let tags = json!({"runtime": "agy", "runtime_version": "2.1.0",
                          "model": "gemini-4-neon", "account": "agy-a"});
        let imp = json!({"account": "agy-b", "binding": worker(), "level": "task-only",
                         "in": "b", "tags": tags});
        assert!(
            usage(&ctx(&["import"], Some(imp))).is_err(),
            "task-only needs no import"
        );
        let imp = json!({"account": "agy-b", "binding": worker(), "level": "replay",
                         "in": "b", "tags": tags, "model": 123});
        assert!(
            usage(&ctx(&["import"], Some(imp))).is_err(),
            "a model that is no string"
        );
        // Review r26 4: the kit's Command alone, with too few arguments, refuses.
        let e = SeatAgy::default().run(&ctx(&["usage"], None)).unwrap_err();
        assert!(e.to_string().contains("usage"), "{e}");
    }

    /// Item 14 of the #2416 ruling: an available isolation names its variable, and a
    /// proven level its pair of models.
    #[test]
    fn describe_gives_the_capability_data_whole() {
        let v = describe_value(
            Some("2.1.0"),
            &[("replay", "gemini-4-neon", "gemini-4-carbon")],
        );
        assert_eq!(
            v,
            json!({
                "runtime": "agy",
                "version": "2.1.0",
                "login_dir": {"available":false},
                "proven": [{"level": "replay", "from": "gemini-4-neon", "to": "gemini-4-carbon"}],
                "fork": false,
            })
        );
        let none = describe_value(None, PROVEN);
        assert_eq!(none["login_dir"], json!({"available": false}));
        assert_eq!(none["proven"], json!([]));
        for p in PROVEN {
            assert!(!p.1.is_empty() && !p.2.is_empty());
        }
    }

    #[test]
    fn accepts_names_task_only_alone_until_a_level_is_proven() {
        let tags = json!({"runtime": "agy", "runtime_version": "2.1.0",
                          "model": "gemini-4-neon", "account": "agy-a"});
        let req = json!({"tags": tags, "account": "agy-b", "model": "gemini-4-neon"});
        assert_eq!(accepts(&req).unwrap(), json!({"levels": ["task-only"]}));
        let bad = json!({"tags": {"runtime": "other", "runtime_version": "1",
                                  "model": "m", "account": "a"},
                         "account": "agy-b", "model": "m"});
        assert_eq!(code(&accepts(&bad).unwrap_err()), "bad-tags");
    }

    /// #4801: where and forget refuse a control seat that has a repo and an issue (that is
    /// a topic sent with the wrong kind), and name the login that is missing.
    #[test]
    fn where_and_forget_refuse_a_control_seat_with_a_topic() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        hgl_ai_kit::adaptor::login::private_dir(&cfg.home.join(crate::agy::auth::NATIVE)).unwrap();
        let control = json!({"account": "agy-a",
                             "binding": binding(json!({"kind": "control", "name": "triage",
                                                       "repo": "demo", "issue": 12}))});
        for f in [where_, forget] {
            let e = f(&cfg, &control).unwrap_err();
            let v = &e.downcast_ref::<WithValue>().unwrap().value;
            assert!(
                v["error"].as_str().unwrap().contains("a control seat"),
                "{v}"
            );
        }
        let ok = json!({"account": "agy-a", "binding": worker()});
        // #2806: signed out, there is nothing to prepare.
        let e = where_(&cfg, &ok).unwrap_err();
        assert_eq!(code(&e), "no-login");
        assert_eq!(e.to_string(), "the login of agy-a is not signed in");
        assert_eq!(forget(&cfg, &ok).unwrap(), json!({"forgotten": false}));
        let login = cfg.checked("agy-a").unwrap();
        drop(session::prepare(&login, &binding_of(&ok).unwrap()).unwrap());
        assert!(login.join("sessions/worker.impl.demo.12.2").is_dir());
        assert_eq!(forget(&cfg, &ok).unwrap(), json!({"forgotten": true}));
        assert_eq!(forget(&cfg, &ok).unwrap(), json!({"forgotten": false}));
        let missing = json!({"account": "agy-b", "binding": worker()});
        assert_eq!(code(&where_(&cfg, &missing).unwrap_err()), "no-login");
        assert_eq!(code(&forget(&cfg, &missing).unwrap_err()), "no-login");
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
        let req = json!({"account": "agy-a", "binding": worker()});
        let login = cfg.checked("agy-a").unwrap();
        let held = session::prepare(&login, &binding_of(&req).unwrap()).unwrap();
        let busy = where_(&cfg, &req).unwrap_err().to_string();
        assert!(busy.contains("in use by another command"), "{busy}");
        drop(held);
        let e = where_(&cfg, &req).unwrap_err().to_string();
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
            let mut all = SeatAgy::default().checks(&ctx).into_iter();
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
        hgl_ai_kit::adaptor::login::private_dir(&root.join(crate::agy::kept::FILE)).unwrap();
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
        let result = describe_with(&cfg, |confined| {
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
        assert_eq!(result.unwrap(), describe_value(Some("1.6.4"), PROVEN));
        assert!(!seen_home.unwrap().exists());

        let missing = describe_with(&cfg, |_| {
            Ok(Err(crate::agy::NoVersion {
                not_installed: true,
                why: "the CLI is not installed".into(),
            }))
        })
        .unwrap_err();
        assert_eq!(code(&missing), "not-installed");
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
            SeatAgy::default()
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
