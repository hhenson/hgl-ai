//! The nine seat commands and health. The kit writes every line and final result.
//! Frame copied from `units/seat-claude/src/commands.rs` (after #2605), adapted for
//! Kimi's single native login (decision 15, as in `seat-agy`) and device sign-in.

use std::ffi::OsStr;
use std::io::{self, BufRead, Read as _, Write};
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use hgl_ai_kit::adaptor::binding::{Binding, account_ok, model_ok};
use hgl_ai_kit::adaptor::login::LoginError;
use hgl_ai_kit::adaptor::proc;
use hgl_ai_kit::command::{self, Command, Ctx, Done, WithValue};
use hgl_ai_kit::way::Check;
use serde_json::{Value, json};

use crate::kimi::session::{self, Level};
use crate::kimi::{Config, RUNTIME, UNIT, auth, login, renewal, run};

/// The levels of a handover that this adaptor's own tests prove on the real CLI, each
/// for a pair of models: none until #2450 probes them.
pub const PROVEN: &[(&str, &str, &str)] = &[];

pub const VERBS: &[&str] = &[
    "describe", "login", "run", "usage", "export", "accepts", "import", "where", "forget",
];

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

impl Command for SeatKimi {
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
            Some("login") => self.sign_in(&cfg, req, out)?,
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
    value["error"] = crate::kimi::run_error(&why).into();
    WithValue::new(anyhow!(why), value).into()
}

impl SeatKimi {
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
        let ready = run::check(&cfg, &args).map_err(cannot_start)?;
        let mut prompt = Vec::new();
        stdin
            .take(run::MAX_PROMPT as u64 + 1)
            .read_to_end(&mut prompt)
            .map_err(|e| cannot_start(format!("reading the prompt: {e}")))?;
        if let Err(why) = crate::kimi::command::check_prompt(&prompt) {
            return Err(cannot_start(why.into()));
        }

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

    fn sign_in(&self, cfg: &Config, req: &Value, out: &mut dyn Write) -> anyhow::Result<Value> {
        let account = str_of(req, "account");
        let by = str_of(req, "by");
        let written = std::cell::RefCell::new(Ok(()));
        let shown = |v: &Value| *written.borrow_mut() = command::write_line(out, v);
        let signed = runtime(async {
            let give_up = login::deadline(cfg);
            login::login(cfg, account, by, give_up, shown).await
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

const USAGE_USAGE: &str = "usage: seat-kimi usage --account NAME --json";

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

/// The capability data, whole (item 14 of the #2416 ruling): Kimi has no separate
/// login directory (v2 `login::supported(Kimi) == false`, decision 15), and each
/// proven level names its pair of models.
pub fn describe_value(version: Option<&str>, proven: &[(&str, &str, &str)]) -> Value {
    let proven: Vec<Value> = proven
        .iter()
        .map(|(level, from, to)| json!({"level": level, "from": from, "to": to}))
        .collect();
    let mut v = json!({
        "runtime": RUNTIME,
        "login_dir": {"available": false},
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
        runtime(async { crate::kimi::version(confined).await })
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
    probe: impl FnOnce(&Config) -> anyhow::Result<Result<String, crate::kimi::NoVersion>>,
) -> anyhow::Result<Value> {
    // Run with a disposable empty HOME so a confined launch does not fail on an
    // ungranted `[seat-kimi] home` (#2847).
    let empty =
        describe_tempdir(cfg).map_err(|e| refuse(None, format!("version probe directory: {e}")))?;
    let mut confined = cfg.clone();
    confined.home = empty.path().to_path_buf();
    confined.env.retain(|(key, _)| key != "HOME");
    confined.env.push(("HOME".into(), empty.path().into()));
    let version = probe(&confined)?;
    let version = version.map_err(|e| refuse(e.not_installed.then_some("not-installed"), e.why))?;
    Ok(describe_value(Some(&version), PROVEN))
}

fn runtime<T>(f: impl std::future::Future<Output = T>) -> anyhow::Result<T> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(rt.block_on(f))
}

fn login_of(cfg: &Config, account: &str, missing: Option<&str>) -> anyhow::Result<PathBuf> {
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

fn store_of(cfg: &Config, account: &str, missing: &str) -> anyhow::Result<Option<PathBuf>> {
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

/// `task-only` alone, until #2450's probes prove `full` or `replay` on the real CLI.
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
fn where_(cfg: &Config, req: &Value) -> anyhow::Result<Value> {
    let b = binding_of(req)?;
    let account = str_of(req, "account");
    expire(cfg, account);
    let login = login_of(cfg, account, Some("no-login"))?;
    // The run would not find it: better refused here than after the launch.
    if let Some(why) = &cfg.apart {
        return Err(refuse(None, why.as_str()));
    }
    let unusable = |e| refuse(None, format!("the binding's directory: {e}"));
    let held = match settle(cfg, &login)? {
        Some(held) => held,
        None => renewal::Held::lock(cfg, &login)
            .map_err(|e| refuse(None, format!("the lock of the login {account}: {e}")))?,
    };
    let claim = session::claim(&login, &b).map_err(unusable)?;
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
            // The binding can hold the only sign-in that still works. Without it, and while a
            // run can still write one, nothing goes.
            let failed = |e| refuse(None, format!("keeping the login's sign-in: {e}"));
            let held = runtime(renewal::settle(cfg, &login))?.map_err(failed)?;
            let forgotten = session::forget(&login, &b, (cfg.clock)(), |dir| held.save_offers(dir))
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
        let file = cfg.logins.root.join(crate::kimi::kept::FILE);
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
    fn usage_errors_are_found_before_the_command_runs() {
        assert!(usage(&ctx(&["describe"], None)).is_ok());
        assert!(usage(&ctx(&["describe", "--bogus"], None)).is_err());
        assert!(usage(&ctx(&["forget", "--bogus"], None)).is_err());
        assert!(usage(&ctx(&["usage", "--account", "kimi-a"], None)).is_ok());
        assert!(usage(&ctx(&["usage", "--account=kimi-a"], None)).is_ok());
        assert!(usage(&ctx(&["usage", "--account=../a"], None)).is_err());
        assert!(usage(&ctx(&["usage", "--account", "../a"], None)).is_err());
        assert!(usage(&ctx(&["usage"], None)).is_err());
        assert!(usage(&ctx(&["nope"], None)).is_err());
        let req = json!({"account": "kimi-a", "binding": worker()});
        assert!(usage(&ctx(&["where"], Some(req.clone()))).is_ok());
        assert!(usage(&ctx(&["where"], None)).is_err());
        assert!(usage(&ctx(&["where"], Some(json!({"account": "kimi-a"})))).is_err());
        assert!(
            usage(&ctx(&["export"], Some(req))).is_err(),
            "no session or out"
        );
        let tags = json!({"runtime": "kimi", "runtime_version": "2.8.1",
                          "model": "kimi-code/k3.1-pro", "account": "kimi-a"});
        let imp = json!({"account": "kimi-b", "binding": worker(), "level": "task-only",
                         "in": "b", "tags": tags});
        assert!(
            usage(&ctx(&["import"], Some(imp))).is_err(),
            "task-only needs no import"
        );
        let imp = json!({"account": "kimi-b", "binding": worker(), "level": "replay",
                         "in": "b", "tags": tags, "model": 123});
        assert!(
            usage(&ctx(&["import"], Some(imp))).is_err(),
            "a model that is no string"
        );
        let e = SeatKimi::default().run(&ctx(&["usage"], None)).unwrap_err();
        assert!(e.to_string().contains("usage"), "{e}");
    }

    /// Item 14 of the #2416 ruling: capability data is reported whole, with `login_dir`
    /// not available and each proven level naming its pair of models.
    #[test]
    fn describe_gives_the_capability_data_whole() {
        let v = describe_value(
            Some("2.8.1"),
            &[("replay", "kimi-code/k3.1-pro", "kimi-code/k3")],
        );
        assert_eq!(
            v,
            json!({
                "runtime": "kimi",
                "version": "2.8.1",
                "login_dir": {"available": false},
                "proven": [{"level": "replay", "from": "kimi-code/k3.1-pro", "to": "kimi-code/k3"}],
                "fork": false,
            })
        );
        let none = describe_value(None, PROVEN);
        assert_eq!(none["login_dir"], json!({"available": false}));
        assert_eq!(none["proven"], json!([]));
    }

    /// #2847: describe uses an empty temporary HOME rather than `[seat-kimi] home`.
    #[test]
    fn describe_runs_probe_with_disposable_empty_home() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        let original = cfg.home.clone();
        let v = describe_with(&cfg, |confined| {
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
        assert_eq!(v["runtime"], "kimi");
        assert_eq!(v["version"], "2.8.1");
        assert_eq!(v["login_dir"]["available"], false);
    }

    #[test]
    fn accepts_names_task_only_alone_until_a_level_is_proven() {
        let tags = json!({"runtime": "kimi", "runtime_version": "2.8.1",
                          "model": "kimi-code/k3.1-pro", "account": "kimi-a"});
        let req = json!({"tags": tags, "account": "kimi-b", "model": "kimi-code/k3.1-pro"});
        assert_eq!(accepts(&req).unwrap(), json!({"levels": ["task-only"]}));
        let bad = json!({"tags": {"runtime": "other", "runtime_version": "1",
                                  "model": "m", "account": "a"},
                         "account": "kimi-b", "model": "m"});
        assert_eq!(code(&accepts(&bad).unwrap_err()), "bad-tags");
    }

    /// Item 9 of #2416 (updated by #4801): where and forget refuse a control seat with a
    /// repo and issue, and signed-out `where` refuses with `no-login`.
    #[test]
    fn where_and_forget_refuse_a_control_seat_with_a_topic() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        hgl_ai_kit::adaptor::login::private_dir(&cfg.home.join(auth::NATIVE)).unwrap();
        let control = json!({"account": "kimi-a",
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
        let ok = json!({"account": "kimi-a", "binding": worker()});
        let e = where_(&cfg, &ok).unwrap_err();
        assert_eq!(code(&e), "no-login");
        assert_eq!(e.to_string(), "the login of kimi-a is not signed in");
        assert_eq!(forget(&cfg, &ok).unwrap(), json!({"forgotten": false}));

        sign_in_native(&cfg.home);
        let dir = where_(&cfg, &ok).unwrap()["dir"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(Path::new(&dir).is_dir());
        assert!(dir.ends_with("sessions/worker.impl.demo.12.2"), "{dir}");
    }

    /// A home that a confined run would not find stops `where`, before anything is made.
    #[test]
    fn where_refuses_a_home_that_no_run_would_find() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = cfg(d.path());
        sign_in_native(&cfg.home);
        cfg.apart = Some("set home".into());
        let request = json!({"account": "kimi-a", "binding": worker()});
        let e = where_(&cfg, &request).unwrap_err();
        assert_eq!(e.to_string(), "set home");
        assert!(!cfg.logins.dir("kimi-a").join("sessions").exists());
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
        let w = where_(&cfg, &json!({"account": "kimi-a", "binding": b1})).unwrap();
        let dir = PathBuf::from(w["dir"].as_str().unwrap());
        let login = cfg.checked("kimi-a").unwrap();
        let parsed_b1 = Binding::from_value(&b1).unwrap();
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
