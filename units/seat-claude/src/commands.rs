//! The nine seat commands and health. The kit writes every line and final result.

use std::ffi::OsStr;
use std::io::{self, BufRead, Read as _, Write};
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use hgl_ai_kit::command::{self, Command, Ctx, Done, WithValue};
use hgl_ai_kit::way::Check;
use serde_json::{Value, json};

use crate::claude::session::{self, Level};
use crate::claude::{Config, RUNTIME, UNIT, VARIABLE, login, renewal, run};
use crate::cli::{MAX_CODE, Paste};
use hgl_ai_kit::adaptor::binding::{Binding, account_ok, model_ok};
use hgl_ai_kit::adaptor::login::{LoginError, binding_dir};
use hgl_ai_kit::adaptor::proc;

/// The levels of a handover that this adaptor's own tests prove on the real CLI, each
/// for a pair of models: none until #2450 probes them.
pub const PROVEN: &[(&str, &str, &str)] = &[];

pub const VERBS: &[&str] = &[
    "describe", "login", "run", "usage", "export", "accepts", "import", "where", "forget",
];

#[derive(Default)]
pub struct SeatClaude<'a> {
    paste: Option<&'a Paste>,
    #[cfg(feature = "integration")]
    stand_in: Option<crate::claude::Settings>,
}

impl<'a> SeatClaude<'a> {
    pub(crate) fn with_paste(paste: &'a Paste) -> Self {
        Self {
            paste: Some(paste),
            #[cfg(feature = "integration")]
            stand_in: None,
        }
    }

    /// The contract CLI supplies both sign-in methods on either test platform.
    #[cfg(feature = "integration")]
    pub fn stand_in(program: &Path, logins: &Path) -> Self {
        Self {
            stand_in: Some(crate::claude::Settings {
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
            let mut cfg = Config::resolve(settings, ctx)?;
            cfg.login_dir = true;
            cfg.device = true;
            return Ok(cfg);
        }
        let host = match &ctx.host_file {
            Some(p) => p.clone(),
            None => hgl_ai_kit::settings::host_file_from(|k| ctx.env.get(OsStr::new(k)).cloned())?,
        };
        load(&host, ctx)
    }
}

impl Command for SeatClaude<'_> {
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
    value["error"] = why.chars().take(500).collect::<String>().into();
    WithValue::new(anyhow!(why), value).into()
}

impl SeatClaude<'_> {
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
        if prompt.len() > run::MAX_PROMPT {
            return Err(cannot_start(format!(
                "the prompt is over {} bytes",
                run::MAX_PROMPT
            )));
        }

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

const USAGE_USAGE: &str = "usage: seat-claude usage --account NAME --json";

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
pub fn describe_value(
    version: Option<&str>,
    login_dir: bool,
    proven: &[(&str, &str, &str)],
) -> Value {
    let login_dir = if login_dir {
        json!({"available": true, "how": "env", "name": VARIABLE})
    } else {
        json!({"available": false})
    };
    let proven: Vec<Value> = proven
        .iter()
        .map(|(level, from, to)| json!({"level": level, "from": from, "to": to}))
        .collect();
    let mut v = json!({
        "runtime": RUNTIME,
        "login_dir": login_dir,
        "proven": proven,
        "fork": false,
    });
    if let Some(version) = version {
        v["version"] = version.into();
    }
    v
}

fn describe(cfg: &Config) -> anyhow::Result<Value> {
    let version = runtime(async { crate::claude::version(cfg).await })?;
    let version = version.map_err(|e| {
        // `not-installed` only where it is so; any other failure has no code.
        refuse(e.not_installed.then_some("not-installed"), e.why)
    })?;
    Ok(describe_value(Some(&version), cfg.login_dir, PROVEN))
}

fn runtime<T>(f: impl std::future::Future<Output = T>) -> anyhow::Result<T> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(rt.block_on(f))
}

/// The login of `account`, checked; a missing one has `missing`'s code.
fn login_of(cfg: &Config, account: &str, missing: Option<&str>) -> anyhow::Result<PathBuf> {
    cfg.logins.checked(account).map_err(|e| match e {
        LoginError::Missing(_) => refuse(missing, format!("no login for the account {account}")),
        e => refuse(None, format!("the login of {account}: {e}")),
    })
}

fn binding_of(req: &Value) -> anyhow::Result<Binding> {
    Binding::from_value(&req["binding"]).map_err(|e| refuse(None, e))
}

fn str_of<'a>(req: &'a Value, k: &str) -> &'a str {
    req[k].as_str().unwrap_or_default()
}

fn usage_of(cfg: &Config, account: &str) -> anyhow::Result<Value> {
    let login = login_of(cfg, account, Some("no-login"))?;
    let src = crate::claude::usage::Sources {
        claude: &cfg.program,
        env: &cfg.env,
        dir: &login,
        timeout: cfg.usage_timeout(),
        cleanup: cfg.cleanup(),
    };
    // The bridge calls this at its own interval, which renews an idle account's login too,
    // and deletes the transcripts whose time is up.
    // The CLI runs in the login's own directory and can renew and note there, so the lock is
    // held until it has ended, also where settling failed: no sign-in comes in between.
    let _held = match runtime(renewal::settle(cfg, &login, renewal::now()))? {
        Ok(held) => held,
        Err(e) => {
            tracing::warn!("the login's sign-in: {e}");
            renewal::Held::lock(&login)
                .map_err(|e| refuse(None, format!("the lock of the login {account}: {e}")))?
        }
    };
    expire(cfg, &login, chrono::Utc::now());
    let got = runtime(crate::claude::usage::collect(&src, &cfg.host, account))?;
    match got {
        Ok(record) => Ok(serde_json::to_value(record)?),
        Err(s) if s.code == Some("not-signed-in") => Err(refuse(
            s.code,
            format!("the login {account} is not signed in"),
        )),
        Err(s) => Err(refuse(s.code, s.why)),
    }
}

/// Without it the command still does its own work, so a failure is a warning.
fn settle(cfg: &Config, login: &Path) -> anyhow::Result<()> {
    if let Err(e) = runtime(renewal::settle(cfg, login, renewal::now()))?.map(drop) {
        tracing::warn!("the login's sign-in: {e}");
    }
    Ok(())
}

/// Delete the transcripts of ended tasks whose time is up; nothing waits for it.
pub(crate) fn expire(cfg: &Config, login: &Path, now: chrono::DateTime<chrono::Utc>) {
    let keep = &cfg.keep_transcripts;
    let Some(time) = keep.time else {
        let why = keep.bad.as_deref().unwrap_or_default();
        tracing::warn!("transcript retention is unknown; skipping expiry: {why}");
        return;
    };
    if let Err(e) = session::expire(login, time, now) {
        tracing::warn!("deleting the old transcripts: {e}");
    }
}

fn export(cfg: &Config, req: &Value) -> anyhow::Result<Value> {
    let account = str_of(req, "account");
    let b = binding_of(req)?;
    let login = login_of(cfg, account, Some("no-session"))?;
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
    session::read_regular(p, session::MAX_BUNDLE).map_err(|e| format!("{}: {e}", p.display()))
}

/// The binding's directory, made ready: cap is given it before the run.
fn where_(cfg: &Config, req: &Value) -> anyhow::Result<Value> {
    let b = binding_of(req)?;
    let login = login_of(cfg, str_of(req, "account"), Some("no-login"))?;
    let dir = session::prepare(&login, &b)
        .map_err(|e| refuse(None, format!("the binding's directory: {e}")))?;
    debug_assert_eq!(dir, binding_dir(&login, &b));
    settle(cfg, &login)?;
    expire(cfg, &login, chrono::Utc::now());
    Ok(json!({ "dir": dir.to_string_lossy() }))
}

fn forget(cfg: &Config, req: &Value) -> anyhow::Result<Value> {
    let b = binding_of(req)?;
    let login = login_of(cfg, str_of(req, "account"), Some("no-login"))?;
    // The binding can hold the only sign-in that still works: without it, nothing goes.
    let failed = |e| refuse(None, format!("keeping the login's sign-in: {e}"));
    let held = runtime(renewal::settle(cfg, &login, renewal::now()))?.map_err(failed)?;
    if held.holds_back(&binding_dir(&login, &b)) {
        return Err(refuse(
            None,
            "the binding holds a newer sign-in, and the vendor did not answer for it",
        ));
    }
    let forgotten = session::forget(&login, &b, chrono::Utc::now())
        .map_err(|e| refuse(None, format!("forgetting: {e}")))?;
    expire(cfg, &login, chrono::Utc::now());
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
        "usage_timeout {:?}, login_timeout {:?}, cleanup_timeout {:?}, drain_timeout {:?}",
        cfg.usage_timeout(),
        cfg.login_timeout(),
        cleanup.gone,
        cleanup.drain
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
    let spec = proc::CmdSpec {
        program: cfg.program.clone(),
        args: Vec::new(),
        env: cfg.env.clone(),
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        input: Vec::new(),
    };
    out.push(match proc::missing_program(&spec) {
        None => Check::ok("cli", format!("{} is there", cfg.program.display())),
        Some(why) => Check::warn("cli", why, "install Claude Code, or set program"),
    });
    out.push(if cfg.login_dir {
        Check::ok("login-dir", format!("{VARIABLE} places each login"))
    } else {
        Check::warn(
            "login-dir",
            "a login directory of its own needs Linux or macOS on this adaptor",
            "serve one login on this host",
        )
    });
    let minutes = |d: std::time::Duration| d.as_secs().div_ceil(60);
    let renewed = format!(
        "a login is renewed {}m before its sign-in ends, of at least {}m",
        minutes(cfg.renew_before),
        minutes(cfg.renew_before_least)
    );
    out.push(match &cfg.renew_before_bad {
        None => Check::ok("renewal", renewed),
        Some(bad) => Check::warn(
            "renewal",
            format!("{renewed}: {bad}"),
            format!("correct renew_before and usage_every in [{UNIT}] of the host file"),
        ),
    });
    let kept = &cfg.keep_transcripts;
    let time = match kept.time.map(|time| time.as_secs()) {
        Some(t) => {
            let period = match t {
                t if t % 86_400 == 0 => format!("{}d", t / 86_400),
                t if t % 3600 == 0 => format!("{}h", t / 3600),
                t => format!("{t}s"),
            };
            format!("the transcript of an ended task is kept for {period}")
        }
        None => "transcript retention is unknown; expiry is skipped".to_string(),
    };
    out.push(match &kept.bad {
        None => Check::ok("transcripts", time),
        Some(bad) => Check::warn(
            "transcripts",
            format!("{time}: {bad}"),
            format!(
                "correct keep_transcripts in [{UNIT}] of the host file, or the logins root that it names"
            ),
        ),
    });
    out.extend(login_checks(&cfg.logins.root));
    out
}

const OPTIONAL_LOGIN_CREDENTIAL_FILES: &[&str] = &[
    ".credentials.json.hgl",
    ".claude.json",
    ".claude.json.hgl",
    "settings.json",
];

const STAGING_CREDENTIAL_FILES: &[&str] = &[
    ".credentials.json",
    ".credentials.json.hgl",
    ".claude.json",
    ".claude.json.hgl",
    "settings.json",
];

const BINDING_CREDENTIAL_FILES: &[&str] = &[
    ".credentials.json",
    ".credentials.json.hgl",
    ".claude.json",
    "settings.json",
];

const FIX_BOTH: &str = "fix login entries and chmod 700/600, or re-run seat-claude login";
const FIX_ENTRY: &str = "remove symlinked or invalid entries and re-run seat-claude login";
const FIX_MODE: &str = "set login dirs to 0700 (owned by this user) and credential files to 0600";
const FIX_OTHER: &str = "check the logins directory and re-run seat-claude login";

#[derive(Default)]
struct LoginReport {
    healthy: usize,
    signed_out: usize,
    issues: Vec<String>,
    leftovers: Vec<String>,
    has_mode_issue: bool,
    has_entry_issue: bool,
    has_renewal_leftover: bool,
    has_staged_signin_leftover: bool,
    has_unknown_lock: bool,
    has_other_leftover: bool,
}

impl LoginReport {
    fn record_entry_issue(&mut self, msg: String) {
        self.issues.push(msg);
        self.has_entry_issue = true;
    }

    fn record_mode_issue(&mut self, msg: String) {
        self.issues.push(msg);
        self.has_mode_issue = true;
    }

    fn record_other_leftover(&mut self, msg: String) {
        self.leftovers.push(msg);
        self.has_other_leftover = true;
    }
}

enum LockProbe {
    Unlocked { _guard: Option<std::fs::File> },
    Held,
    Unknown(String),
}

enum StageLockState {
    Active,
    Stale,
    Unknown(String),
}

fn classify_staged_sign_in(
    login_fd: std::os::fd::BorrowedFd<'_>,
    stage_fd: std::os::fd::BorrowedFd<'_>,
    login_lock: &LockProbe,
    probe_child: impl FnOnce(std::os::fd::BorrowedFd<'_>) -> LockProbe,
) -> StageLockState {
    // Acquire and retain the parent `.sign-in.lock` probe before probing the child
    // `.renewal.lock`, matching `Staged::new`'s handoff order (parent -> child ->
    // drop parent) so an in-progress creation cannot slip between the two probes.
    let making_reprobe = if matches!(login_lock, LockProbe::Unlocked { _guard: None }) {
        Some(probe_lock_at(login_fd, ".sign-in.lock"))
    } else {
        None
    };
    let making = making_reprobe.as_ref().unwrap_or(login_lock);
    let stage_lock = match making {
        LockProbe::Held => LockProbe::Held,
        _ => probe_child(stage_fd),
    };
    let state = match (making, &stage_lock) {
        (LockProbe::Held, _) | (_, LockProbe::Held) => StageLockState::Active,
        (LockProbe::Unknown(why), _) | (_, LockProbe::Unknown(why)) => {
            StageLockState::Unknown(why.clone())
        }
        (LockProbe::Unlocked { .. }, LockProbe::Unlocked { .. }) => StageLockState::Stale,
    };
    drop(stage_lock);
    drop(making_reprobe);
    state
}

fn count_word(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn safe_name(name: &str) -> String {
    if name.chars().any(char::is_control) {
        name.escape_default().to_string()
    } else {
        name.to_owned()
    }
}

fn permissive_mode(meta: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    let mode = meta.mode() & 0o7777;
    (mode & 0o077 != 0).then_some(mode)
}

fn check_account_dir_unix(
    account: &str,
    meta: &std::fs::Metadata,
    report: &mut LoginReport,
) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let mut clean = true;
    // SAFETY: geteuid has no preconditions.
    let euid: u32 = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        let msg = format!("{account}: not owned by the current user");
        report.record_mode_issue(msg);
        clean = false;
    }
    let mode = meta.mode() & 0o7777;
    if mode != 0o700 {
        let msg = format!("{account}: mode {mode:04o} (expected 0700)");
        report.record_mode_issue(msg);
        clean = false;
    }
    clean
}

fn open_dir_nofollow(
    parent: impl std::os::fd::AsFd,
    name: &Path,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, openat};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    openat(parent, name, flags, Mode::empty())
}

fn probe_lock_at(dir_fd: std::os::fd::BorrowedFd<'_>, lock_name: &str) -> LockProbe {
    use rustix::fs::{Mode, OFlags, openat};
    use rustix::io::Errno;

    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = match openat(dir_fd, lock_name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return LockProbe::Unlocked { _guard: None },
        Err(e) => return LockProbe::Unknown(io::Error::from(e).to_string()),
    };
    let file = std::fs::File::from(fd);
    match file.metadata() {
        Ok(m) if m.is_file() => {}
        Ok(_) => return LockProbe::Unknown("lock path is not a regular file".into()),
        Err(e) => return LockProbe::Unknown(e.to_string()),
    }
    match file.try_lock_shared() {
        Ok(()) => LockProbe::Unlocked { _guard: Some(file) },
        Err(std::fs::TryLockError::WouldBlock) => LockProbe::Held,
        Err(std::fs::TryLockError::Error(e)) => LockProbe::Unknown(e.to_string()),
    }
}

fn sorted_entries(dir: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let mut items = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        items.push((name, entry.path()));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(items)
}

fn is_canonical_uuid(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok_and(|u| u.to_string() == s)
}

fn is_staged_sign_in_name(name: &str) -> bool {
    name.strip_prefix("sign-in.").is_some_and(is_canonical_uuid)
}

fn is_hgl_tmp_name(name: &str) -> bool {
    name.strip_prefix(".hgl-tmp-")
        .is_some_and(is_canonical_uuid)
}

fn inspect_credential_file(path: &Path, label: &str, report: &mut LoginReport) -> bool {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
        Err(e) => {
            report.record_entry_issue(format!("{label}: cannot inspect ({e})"));
            return false;
        }
    };
    if meta.file_type().is_symlink() {
        report.record_entry_issue(format!("{label}: symlink"));
        return false;
    }
    if !meta.is_file() {
        report.record_entry_issue(format!("{label}: not a regular file"));
        return false;
    }
    if let Some(mode) = permissive_mode(&meta) {
        let msg = format!("{label}: mode {mode:04o} is group/world-accessible");
        report.record_mode_issue(msg);
        return false;
    }
    true
}

fn inspect_credential_file_at(
    dir_fd: std::os::fd::BorrowedFd<'_>,
    file: &str,
    label: &str,
    report: &mut LoginReport,
) -> bool {
    use rustix::fs::{AtFlags, FileType, statat};
    use rustix::io::Errno;

    let st = match statat(dir_fd, file, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return true,
        Err(e) => {
            let err = io::Error::from(e);
            report.record_entry_issue(format!("{label}: cannot inspect ({err})"));
            return false;
        }
    };
    let kind = FileType::from_raw_mode(st.st_mode as _);
    if kind == FileType::Symlink {
        report.record_entry_issue(format!("{label}: symlink"));
        return false;
    }
    if kind != FileType::RegularFile {
        report.record_entry_issue(format!("{label}: not a regular file"));
        return false;
    }
    let mode = st.st_mode & 0o7777;
    if mode & 0o077 != 0 {
        let msg = format!("{label}: mode {mode:04o} is group/world-accessible");
        report.record_mode_issue(msg);
        return false;
    }
    true
}

fn inspect_leftover_dir(dir: &Path, label: &str, report: &mut LoginReport) {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => {
            let msg = format!("{label}: cannot inspect ({e})");
            report.record_other_leftover(msg);
            return;
        }
    };
    if !meta.is_dir() {
        report.record_other_leftover(format!("{label}: not a directory"));
        return;
    }
    match sorted_entries(dir) {
        Ok(entries) if !entries.is_empty() => {
            let count = count_word(entries.len(), "leftover entry", "leftover entries");
            report.record_other_leftover(format!("{label} ({count})"));
        }
        Ok(_) => {}
        Err(e) => {
            report.record_other_leftover(format!("{label}: cannot read ({e})"));
        }
    }
}

fn inspect_hgl_tmp_dir(dir: &Path, label: &str, one: &str, many: &str, report: &mut LoginReport) {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => {
            let msg = format!("{label}: cannot inspect ({e})");
            report.record_other_leftover(msg);
            return;
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    let entries = match sorted_entries(dir) {
        Ok(e) => e,
        Err(e) => {
            let msg = format!("{label}: cannot read ({e})");
            report.record_other_leftover(msg);
            return;
        }
    };
    let count = entries
        .iter()
        .filter(|(name, _)| is_hgl_tmp_name(name))
        .count();
    if count > 0 {
        let what = count_word(count, one, many);
        report.record_other_leftover(format!("{label} ({what})"));
    }
}

fn inspect_staging_dir(
    login_fd: std::os::fd::BorrowedFd<'_>,
    account: &str,
    name: &str,
    login_lock: &LockProbe,
    is_renewal: bool,
    report: &mut LoginReport,
) -> bool {
    use rustix::fs::{AtFlags, FileType, fstat, statat};
    use rustix::io::Errno;
    use std::os::fd::AsFd as _;

    let label = format!("{account}/{name}");
    // Validate and pin the staging directory relative to login_fd without following
    // symlinks before probing any lock or credential file inside it.
    let st = match statat(login_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return true,
        Err(e) => {
            let err = io::Error::from(e);
            report.record_entry_issue(format!("{label}: cannot inspect ({err})"));
            return false;
        }
    };
    let kind = FileType::from_raw_mode(st.st_mode as _);
    if kind == FileType::Symlink {
        report.record_entry_issue(format!("{label}: symlink"));
        return false;
    }
    if kind != FileType::Directory {
        report.record_other_leftover(format!("{label}: not a directory"));
        return true;
    }
    let stage_fd = match open_dir_nofollow(login_fd, Path::new(name)) {
        Ok(fd) => fd,
        Err(Errno::LOOP) => {
            report.record_entry_issue(format!("{label}: symlink"));
            return false;
        }
        Err(Errno::NOENT) => return true,
        Err(e) => {
            let err = io::Error::from(e);
            report.record_entry_issue(format!("{label}: cannot open ({err})"));
            return false;
        }
    };
    let mut clean = true;
    if let Ok(fst) = fstat(&stage_fd) {
        let mode = fst.st_mode & 0o7777;
        if mode & 0o077 != 0 {
            let msg = format!("{label}: mode {mode:04o} is group/world-accessible");
            report.record_mode_issue(msg);
            clean = false;
        }
    }
    for file in STAGING_CREDENTIAL_FILES {
        let flabel = format!("{label}/{file}");
        if !inspect_credential_file_at(stage_fd.as_fd(), file, &flabel, report) {
            clean = false;
        }
    }
    if is_renewal {
        // Re-probe if no lock file existed before enumerating entries.
        let reprobe = if matches!(login_lock, LockProbe::Unlocked { _guard: None }) {
            Some(probe_lock_at(login_fd, ".renewal.lock"))
        } else {
            None
        };
        let effective = reprobe.as_ref().unwrap_or(login_lock);
        match effective {
            LockProbe::Held => {}
            LockProbe::Unknown(why) => {
                let msg = format!("{label} (renewal lock status unknown: {why})");
                report.leftovers.push(msg);
                report.has_renewal_leftover = true;
                report.has_unknown_lock = true;
            }
            LockProbe::Unlocked { .. } => {
                let what = if name == "renewal" {
                    "interrupted renewal directory"
                } else {
                    "pending renewal offer directory"
                };
                report.leftovers.push(format!("{label} ({what})"));
                report.has_renewal_leftover = true;
            }
        }
    } else {
        match classify_staged_sign_in(login_fd, stage_fd.as_fd(), login_lock, |fd| {
            probe_lock_at(fd, ".renewal.lock")
        }) {
            StageLockState::Active => {}
            StageLockState::Unknown(why) => {
                let msg = format!("{label} (sign-in lock status unknown: {why})");
                report.leftovers.push(msg);
                report.has_unknown_lock = true;
            }
            StageLockState::Stale => {
                report
                    .leftovers
                    .push(format!("{label} (stale sign-in directory)"));
                report.has_staged_signin_leftover = true;
            }
        }
    }
    clean
}

fn inspect_sessions_dir(account: &str, login_dir: &Path, report: &mut LoginReport) -> bool {
    let sessions = login_dir.join("sessions");
    let meta = match std::fs::symlink_metadata(&sessions) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
        Err(e) => {
            let msg = format!("{account}/sessions: cannot inspect ({e})");
            report.record_entry_issue(msg);
            return false;
        }
    };
    if meta.file_type().is_symlink() {
        report.record_entry_issue(format!("{account}/sessions: symlink"));
        return false;
    }
    if !meta.is_dir() {
        let msg = format!("{account}/sessions: not a directory");
        report.record_entry_issue(msg);
        return false;
    }

    inspect_leftover_dir(
        &sessions.join(".ending"),
        &format!("{account}/sessions/.ending"),
        report,
    );
    inspect_leftover_dir(
        &sessions.join(".importing"),
        &format!("{account}/sessions/.importing"),
        report,
    );
    inspect_hgl_tmp_dir(
        &sessions.join(".forgotten"),
        &format!("{account}/sessions/.forgotten"),
        "leftover temp file",
        "leftover temp files",
        report,
    );

    let entries = match sorted_entries(&sessions) {
        Ok(e) => e,
        Err(e) => {
            let msg = format!("{account}/sessions: cannot read ({e})");
            report.record_entry_issue(msg);
            return false;
        }
    };

    let mut clean = true;
    let mut sessions_tmp = 0usize;
    for (raw_name, path) in entries {
        if matches!(
            raw_name.as_str(),
            ".ended" | ".forgotten" | ".ending" | ".importing"
        ) {
            continue;
        }
        if is_hgl_tmp_name(&raw_name) {
            sessions_tmp += 1;
            continue;
        }
        if raw_name.starts_with('.') {
            continue;
        }
        let name = safe_name(&raw_name);
        let bmeta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                let msg = format!("{account}/sessions/{name}: cannot inspect ({e})");
                report.record_entry_issue(msg);
                clean = false;
                continue;
            }
        };
        if bmeta.file_type().is_symlink() {
            let msg = format!("{account}/sessions/{name}: symlink");
            report.record_entry_issue(msg);
            clean = false;
            continue;
        }
        if !bmeta.is_dir() {
            continue;
        }
        for file in BINDING_CREDENTIAL_FILES {
            let label = format!("{account}/sessions/{name}/{file}");
            if !inspect_credential_file(&path.join(file), &label, report) {
                clean = false;
            }
        }
        inspect_hgl_tmp_dir(
            &path,
            &format!("{account}/sessions/{name}"),
            "leftover temp file",
            "leftover temp files",
            report,
        );
        let projects = path.join("projects");
        match std::fs::symlink_metadata(&projects) {
            Ok(m) if m.is_dir() => {
                inspect_hgl_tmp_dir(
                    &projects.join("imported"),
                    &format!("{account}/sessions/{name}/projects/imported"),
                    "leftover import temp file",
                    "leftover import temp files",
                    report,
                );
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                let msg = format!("{account}/sessions/{name}/projects: cannot inspect ({e})");
                report.record_other_leftover(msg);
            }
        }
    }
    if sessions_tmp > 0 {
        let what = count_word(sessions_tmp, "leftover temp entry", "leftover temp entries");
        report.record_other_leftover(format!("{account}/sessions ({what})"));
    }
    clean
}

fn inspect_login_dir(account: &str, path: &Path, report: &mut LoginReport) {
    use rustix::fs::{AtFlags, CWD, statat};
    use rustix::io::Errno;
    use std::os::fd::AsFd as _;

    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            let msg = format!("{account}: cannot inspect ({e})");
            report.record_entry_issue(msg);
            return;
        }
    };
    if meta.file_type().is_symlink() {
        let msg = format!("{account}: symlink where a login directory is expected");
        report.record_entry_issue(msg);
        return;
    }
    if !meta.is_dir() {
        report.record_entry_issue(format!("{account}: not a directory"));
        return;
    }
    let mut clean = check_account_dir_unix(account, &meta, report);
    let login_fd = match open_dir_nofollow(CWD, path) {
        Ok(fd) => fd,
        Err(Errno::LOOP) => {
            let msg = format!("{account}: symlink where a login directory is expected");
            report.record_entry_issue(msg);
            return;
        }
        Err(e) => {
            let err = io::Error::from(e);
            report.record_entry_issue(format!("{account}: cannot open ({err})"));
            return;
        }
    };
    let signed_in = match statat(
        login_fd.as_fd(),
        ".credentials.json",
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Err(Errno::NOENT) => false,
        _ => {
            let label = format!("{account}/.credentials.json");
            if !inspect_credential_file_at(login_fd.as_fd(), ".credentials.json", &label, report) {
                clean = false;
            }
            true
        }
    };
    for file in OPTIONAL_LOGIN_CREDENTIAL_FILES {
        let label = format!("{account}/{file}");
        if !inspect_credential_file_at(login_fd.as_fd(), file, &label, report) {
            clean = false;
        }
    }
    // Hold shared lock probes across entry enumeration and staging-dir inspection
    // so an active renewal or sign-in starting mid-scan is not misclassified as stale.
    let renewal_lock = probe_lock_at(login_fd.as_fd(), ".renewal.lock");
    let staging_lock = probe_lock_at(login_fd.as_fd(), ".sign-in.lock");
    match sorted_entries(path) {
        Ok(entries) => {
            let mut tmp_count = 0usize;
            for (name, _) in entries {
                if matches!(name.as_str(), "renewal" | "renewal.offer") {
                    if !inspect_staging_dir(
                        login_fd.as_fd(),
                        account,
                        &name,
                        &renewal_lock,
                        true,
                        report,
                    ) {
                        clean = false;
                    }
                } else if is_staged_sign_in_name(&name) {
                    if !inspect_staging_dir(
                        login_fd.as_fd(),
                        account,
                        &name,
                        &staging_lock,
                        false,
                        report,
                    ) {
                        clean = false;
                    }
                } else if is_hgl_tmp_name(&name) {
                    tmp_count += 1;
                }
            }
            if tmp_count > 0 {
                let what = count_word(tmp_count, "leftover temp entry", "leftover temp entries");
                report.record_other_leftover(format!("{account} ({what})"));
            }
        }
        Err(e) => {
            report.record_entry_issue(format!("{account}: cannot read ({e})"));
            clean = false;
        }
    }
    drop(staging_lock);
    drop(renewal_lock);
    if !inspect_sessions_dir(account, path, report) {
        clean = false;
    }
    if clean {
        if signed_in {
            report.healthy += 1;
        } else {
            report.signed_out += 1;
        }
    }
}

fn leftovers_fix(report: &LoginReport) -> String {
    let mut parts = Vec::new();
    if report.has_renewal_leftover {
        parts.push(
            "run seat-claude usage --account NAME to retry recovery of renewal/renewal.offer; \
             never delete renewal or renewal.offer directly",
        );
    }
    if report.has_staged_signin_leftover {
        parts.push(
            "abandoned sign-in.<uuid> directories are cleared on the next intentional \
             seat-claude login (or remove them once no login is running)",
        );
    }
    if report.has_unknown_lock {
        parts.push(
            "check lock file permissions and verify no active login or renewal before cleanup",
        );
    }
    if report.has_other_leftover {
        parts.push(
            "ensure no forget or import is running, then inspect and remove leftover \
             .ending or .hgl-tmp entries",
        );
    }
    if parts.is_empty() {
        "inspect leftover entries before removing them".into()
    } else {
        parts.join("; ")
    }
}

fn login_checks(root: &Path) -> Vec<Check> {
    let meta = match std::fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return vec![Check::warn("logins", "no login yet", "seat-claude login")];
        }
        Err(e) => {
            return vec![Check::fail(
                "logins",
                format!("cannot inspect the logins' directory: {e}"),
                "check permissions on the logins directory",
            )];
        }
    };
    if meta.file_type().is_symlink() {
        return vec![Check::fail(
            "logins",
            "the logins' path is a symlink",
            "set logins to a directory",
        )];
    }
    if !meta.is_dir() {
        return vec![Check::fail(
            "logins",
            "the logins' path is not a directory",
            "set logins to a directory",
        )];
    }
    let entries = match sorted_entries(root) {
        Ok(e) => e,
        Err(e) => {
            return vec![Check::fail(
                "logins",
                format!("cannot read the logins' directory: {e}"),
                "check permissions on the logins directory",
            )];
        }
    };

    let mut report = LoginReport::default();
    for (raw_name, path) in entries {
        if raw_name.starts_with('.') {
            continue;
        }
        let name = safe_name(&raw_name);
        inspect_login_dir(&name, &path, &mut report);
    }

    let healthy = count_word(report.healthy, "healthy account", "healthy accounts");
    let summary = if report.signed_out > 0 {
        format!("{healthy}, {} signed out", report.signed_out)
    } else {
        healthy
    };
    let mut out = Vec::new();
    if report.issues.is_empty() {
        out.push(Check::ok(
            "logins",
            format!("the logins' directory is there ({summary})"),
        ));
    } else {
        let fix = match (report.has_entry_issue, report.has_mode_issue) {
            (true, true) => FIX_BOTH,
            (true, false) => FIX_ENTRY,
            (false, true) => FIX_MODE,
            (false, false) => FIX_OTHER,
        };
        out.push(Check::fail(
            "logins",
            format!("{summary}; {}", report.issues.join("; ")),
            fix,
        ));
    }
    if !report.leftovers.is_empty() {
        out.push(Check::warn(
            "login-leftovers",
            report.leftovers.join("; "),
            leftovers_fix(&report),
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
        Config::resolve(
            &crate::claude::Settings {
                logins: Some(root.join("logins").to_string_lossy().into_owned()),
                program: Some("/nonexistent/claude".into()),
                host: Some("h".into()),
                ..Default::default()
            },
            &Default::default(),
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
        assert!(usage(&ctx(&["usage", "--account", "claude-a"], None)).is_ok());
        assert!(usage(&ctx(&["usage", "--account=claude-a"], None)).is_ok());
        assert!(usage(&ctx(&["usage", "--account=../a"], None)).is_err());
        assert!(usage(&ctx(&["usage", "--account", "../a"], None)).is_err());
        assert!(usage(&ctx(&["usage"], None)).is_err());
        assert!(usage(&ctx(&["nope"], None)).is_err());
        let req = json!({"account": "claude-a", "binding": worker()});
        assert!(usage(&ctx(&["where"], Some(req.clone()))).is_ok());
        assert!(usage(&ctx(&["where"], None)).is_err());
        assert!(usage(&ctx(&["where"], Some(json!({"account": "claude-a"})))).is_err());
        assert!(
            usage(&ctx(&["export"], Some(req))).is_err(),
            "no session or out"
        );
        let tags = json!({"runtime": "claude", "runtime_version": "2.1.0",
                          "model": "claude-opus-5-5", "account": "claude-a"});
        let imp = json!({"account": "claude-b", "binding": worker(), "level": "task-only",
                         "in": "b", "tags": tags});
        assert!(
            usage(&ctx(&["import"], Some(imp))).is_err(),
            "task-only needs no import"
        );
        let imp = json!({"account": "claude-b", "binding": worker(), "level": "replay",
                         "in": "b", "tags": tags, "model": 123});
        assert!(
            usage(&ctx(&["import"], Some(imp))).is_err(),
            "a model that is no string"
        );
        // Review r26 4: the kit's Command alone, with too few arguments, refuses.
        let e = SeatClaude::default()
            .run(&ctx(&["usage"], None))
            .unwrap_err();
        assert!(e.to_string().contains("usage"), "{e}");
    }

    /// Item 14 of the #2416 ruling: an available isolation names its variable, and a
    /// proven level its pair of models.
    #[test]
    fn describe_gives_the_capability_data_whole() {
        let v = describe_value(
            Some("2.1.0"),
            true,
            &[("replay", "claude-opus-5-5", "claude-sonnet-5-5")],
        );
        assert_eq!(
            v,
            json!({
                "runtime": "claude",
                "version": "2.1.0",
                "login_dir": {"available": true, "how": "env", "name": "CLAUDE_CONFIG_DIR"},
                "proven": [{"level": "replay", "from": "claude-opus-5-5", "to": "claude-sonnet-5-5"}],
                "fork": false,
            })
        );
        let none = describe_value(None, false, PROVEN);
        assert_eq!(none["login_dir"], json!({"available": false}));
        assert_eq!(none["proven"], json!([]));
        for p in PROVEN {
            assert!(!p.1.is_empty() && !p.2.is_empty());
        }
        assert_eq!(
            describe_value(None, crate::claude::LOGIN_DIR, PROVEN)["login_dir"]["available"],
            cfg!(any(target_os = "linux", target_os = "macos"))
        );
    }

    #[test]
    fn accepts_names_task_only_alone_until_a_level_is_proven() {
        let tags = json!({"runtime": "claude", "runtime_version": "2.1.0",
                          "model": "claude-opus-5-5", "account": "claude-a"});
        let req = json!({"tags": tags, "account": "claude-b", "model": "claude-opus-5-5"});
        assert_eq!(accepts(&req).unwrap(), json!({"levels": ["task-only"]}));
        let bad = json!({"tags": {"runtime": "other", "runtime_version": "1",
                                  "model": "m", "account": "a"},
                         "account": "claude-b", "model": "m"});
        assert_eq!(code(&accepts(&bad).unwrap_err()), "bad-tags");
    }

    /// #4801: where and forget refuse a control seat that has a repo and an issue (that is
    /// a topic sent with the wrong kind), and name the login that is missing.
    #[test]
    fn where_and_forget_refuse_a_control_seat_with_a_topic() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        cfg.logins.create("claude-a").unwrap();
        let control = json!({"account": "claude-a",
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
        let ok = json!({"account": "claude-a", "binding": worker()});
        let dir = where_(&cfg, &ok).unwrap()["dir"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(Path::new(&dir).is_dir());
        assert!(dir.ends_with("sessions/worker.impl.demo.12.2"), "{dir}");
        assert_eq!(forget(&cfg, &ok).unwrap(), json!({"forgotten": true}));
        assert_eq!(forget(&cfg, &ok).unwrap(), json!({"forgotten": false}));
        let missing = json!({"account": "claude-b", "binding": worker()});
        assert_eq!(code(&where_(&cfg, &missing).unwrap_err()), "no-login");
        assert_eq!(code(&forget(&cfg, &missing).unwrap_err()), "no-login");
    }

    #[test]
    fn a_login_with_no_credentials_is_not_signed_in() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        assert_eq!(code(&usage_of(&cfg, "claude-b").unwrap_err()), "no-login");
        cfg.logins.create("claude-b").unwrap();
        let e = usage_of(&cfg, "claude-b").unwrap_err();
        assert_eq!(code(&e), "not-signed-in");
        assert_eq!(e.to_string(), "the login claude-b is not signed in");
    }

    #[test]
    fn import_refuses_another_runtime_and_a_bundle_that_is_not_there() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        cfg.logins.create("claude-b").unwrap();
        let mut req = json!({"account": "claude-b", "binding": worker(), "level": "replay",
            "in": d.path().join("none").to_string_lossy(),
            "tags": {"runtime": "codex", "runtime_version": "1", "model": "gpt-5",
                     "account": "codex-a"}});
        assert_eq!(code(&import(&cfg, &req).unwrap_err()), "not-accepted");
        req["tags"]["runtime"] = "claude".into();
        assert_eq!(code(&import(&cfg, &req).unwrap_err()), "bad-bundle");
    }

    #[test]
    fn read_bundle_refuses_symlinks_fifos_and_directories() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::symlink;

        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        cfg.logins.create("claude-b").unwrap();

        let regular = d.path().join("bundle.jsonl");
        std::fs::write(&regular, b"{\"sessionId\":\"id-1\"}\n").unwrap();
        assert_eq!(
            read_bundle(&regular).unwrap(),
            b"{\"sessionId\":\"id-1\"}\n"
        );

        let link = d.path().join("link.jsonl");
        symlink(&regular, &link).unwrap();
        assert!(read_bundle(&link).is_err());

        let fifo = d.path().join("bundle.fifo");
        let raw = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `raw` is a live NUL-terminated path in the test's temporary directory.
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        assert!(read_bundle(&fifo).is_err());

        let dir = d.path().join("bundle.dir");
        std::fs::create_dir(&dir).unwrap();
        assert!(read_bundle(&dir).is_err());

        for bad in [&link, &fifo, &dir] {
            let req = json!({
                "account": "claude-b",
                "binding": worker(),
                "level": "full",
                "in": bad.to_string_lossy(),
                "tags": {
                    "runtime": "claude",
                    "runtime_version": "2.1.0",
                    "model": "claude-opus-5-5",
                    "account": "claude-a",
                },
            });
            assert_eq!(code(&import(&cfg, &req).unwrap_err()), "bad-bundle");
        }
    }

    #[test]
    fn oversized_bundle_import_preserves_prior_binding() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        let login = cfg.logins.create("claude-b").unwrap();
        let b = Binding::from_value(&worker()).unwrap();
        let original = "{\"type\":\"user\",\"sessionId\":\"id-1\"}\n";
        let prior = session::import(
            &login,
            &b,
            original.as_bytes(),
            Level::Full,
            "claude-opus-5-5",
            "2.1.0",
            "claude-opus-5-5",
        )
        .unwrap();
        let dir = binding_dir(&login, &b);
        let huge = d.path().join("huge.jsonl");
        let f = std::fs::File::create(&huge).unwrap();
        f.set_len(session::MAX_BUNDLE + 1).unwrap();
        let req = json!({
            "account": "claude-b",
            "binding": worker(),
            "level": "full",
            "in": huge.to_string_lossy(),
            "tags": {
                "runtime": "claude",
                "runtime_version": "2.1.0",
                "model": "claude-opus-5-5",
                "account": "claude-a",
            },
        });
        assert_eq!(code(&import(&cfg, &req).unwrap_err()), "bad-bundle");
        assert_eq!(session::read_tag(&dir), Some(prior));
        let kept = session::find(&dir, "id-1").unwrap();
        assert_eq!(std::fs::read_to_string(kept).unwrap(), original);
    }

    #[test]
    fn where_and_forget_separate_mixed_case_bindings_from_unsuffixed_paths() {
        use hgl_ai_kit::adaptor::login::private_dir;

        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        let login = cfg.logins.create("claude-a").unwrap();

        let legacy_dir = login.join("sessions/worker.impl.Demo.12.2");
        private_dir(&legacy_dir).unwrap();
        std::fs::write(legacy_dir.join("legacy.txt"), "legacy session").unwrap();
        let legacy_mark = login.join("sessions/.forgotten/worker.impl.Demo.12.2");
        private_dir(legacy_mark.parent().unwrap()).unwrap();
        std::fs::write(&legacy_mark, "legacy-id\n").unwrap();

        let mixed = binding(json!({
            "kind": "worker",
            "role": "impl",
            "repo": "Demo",
            "issue": 12,
        }));
        let mixed_req = json!({"account": "claude-a", "binding": mixed});
        let out = where_(&cfg, &mixed_req).unwrap();
        let mixed_dir = PathBuf::from(out["dir"].as_str().unwrap());
        assert!(mixed_dir.is_dir());
        assert!(
            mixed_dir.ends_with("sessions/worker.impl.demo.12.2~8"),
            "{}",
            mixed_dir.display()
        );
        let b = Binding::from_value(&mixed).unwrap();
        session::write_tag(
            &mixed_dir,
            &session::Tag {
                name: b.session_name("claude-opus-5-5"),
                id: "mixed-id".into(),
                model: "claude-opus-5-5".into(),
                runtime_version: Some("2.1.0".into()),
            },
        )
        .unwrap();

        let forgotten = forget(&cfg, &mixed_req).unwrap();
        assert_eq!(forgotten, json!({"forgotten": true}));
        assert!(!mixed_dir.exists());
        let mixed_mark = login.join("sessions/.forgotten/worker.impl.demo.12.2~8");
        let mark_text = std::fs::read_to_string(&mixed_mark).unwrap();
        assert!(mark_text.contains("mixed-id"));
        let legacy_text = std::fs::read_to_string(legacy_dir.join("legacy.txt")).unwrap();
        assert_eq!(legacy_text, "legacy session");
        let legacy_mark_text = std::fs::read_to_string(&legacy_mark).unwrap();
        assert_eq!(legacy_mark_text, "legacy-id\n");

        // On case-insensitive volumes an unsuffixed legacy mixed-case entry aliases
        // the all-lowercase binding's path; on case-sensitive volumes they stay separate.
        let lower_path = login.join("sessions/worker.impl.demo.12.2");
        let aliases_legacy = lower_path.exists();
        let lower_req = json!({"account": "claude-a", "binding": worker()});
        let out = where_(&cfg, &lower_req).unwrap();
        let lower_dir = PathBuf::from(out["dir"].as_str().unwrap());
        assert!(lower_dir.ends_with("sessions/worker.impl.demo.12.2"));
        assert_ne!(lower_dir, mixed_dir);
        assert_eq!(lower_dir.join("legacy.txt").exists(), aliases_legacy);
        let forgotten = forget(&cfg, &lower_req).unwrap();
        assert_eq!(forgotten, json!({"forgotten": true}));
        assert_eq!(legacy_dir.exists(), !aliases_legacy);
    }

    fn check_of<'a>(list: &'a [Check], name: &str) -> &'a Check {
        list.iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("missing check {name}: {list:?}"))
    }

    #[test]
    fn unreadable_last_good_retention_preserves_transcripts() {
        for (kind, reason) in [
            (
                "malformed file",
                ".keep_transcripts does not contain a duration",
            ),
            ("directory", "cannot read .keep_transcripts"),
            ("dangling symlink", "cannot read .keep_transcripts"),
        ] {
            let d = tempfile::tempdir().unwrap();
            let logins = d.path().join("logins");
            hgl_ai_kit::adaptor::login::private_dir(&logins).unwrap();
            let last_good = logins.join(".keep_transcripts");
            match kind {
                "malformed file" => write_private(&last_good, "invalid", 0o600),
                "directory" => std::fs::create_dir(&last_good).unwrap(),
                "dangling symlink" => {
                    std::os::unix::fs::symlink("missing-retention", &last_good).unwrap();
                }
                _ => unreachable!(),
            }
            let check = retention_case(d.path(), "soon", None, "20261201T000000000Z", false);
            assert_eq!(check.level, hgl_ai_kit::way::Level::Warn);
            assert!(check.detail.contains("transcript retention is unknown"));
            assert!(check.detail.contains(reason), "{check:?}");
        }
    }

    #[test]
    fn expiry_uses_the_default_last_good_corrected_and_zero_periods() {
        for (written, saved, ended, removed, period) in [
            ("soon", None, "20261201T000000000Z", true, "14d"),
            ("soon", Some("90d"), "20261201T000000000Z", false, "90d"),
            ("14d", Some("invalid"), "20261201T000000000Z", true, "14d"),
            ("0d", Some("90d"), "20261221T000000000Z", true, "0d"),
        ] {
            let d = tempfile::tempdir().unwrap();
            let check = retention_case(d.path(), written, saved, ended, removed);
            assert!(
                check.detail.contains(&format!("kept for {period}")),
                "{check:?}"
            );
        }
    }

    /// Review of hgl-ai#7905: a good time that cannot be noted deletes nothing, and health
    /// says so.
    #[test]
    fn a_time_that_an_unsafe_root_cannot_note_deletes_nothing() {
        use std::os::unix::fs::PermissionsExt as _;

        let d = tempfile::tempdir().unwrap();
        let logins = d.path().join("logins");
        hgl_ai_kit::adaptor::login::private_dir(&logins).unwrap();
        std::fs::set_permissions(&logins, std::fs::Permissions::from_mode(0o775)).unwrap();
        let check = retention_case(d.path(), "1d", Some("0d"), "20261201T000000000Z", false);
        assert_eq!(check.level, hgl_ai_kit::way::Level::Warn);
        assert!(check.detail.contains("expiry is skipped"), "{check:?}");
        assert!(check.detail.contains("root is not safe"), "{check:?}");
    }

    /// hgl-ai#8184: health warns where a command cannot note the time, and writes nothing.
    #[test]
    fn health_foresees_a_time_that_no_command_can_note() {
        use hgl_ai_kit::way::Level as HealthLevel;

        for (made, obstacle) in [
            (true, None),
            (true, Some(".keep_transcripts")),
            (true, Some(".hgl-settings.lock")),
            // The root is still to be made.
            (false, None),
        ] {
            let d = tempfile::tempdir().unwrap();
            let home = d.path().canonicalize().unwrap();
            let (host, logins) = (home.join("host.toml"), home.join("logins"));
            if made {
                hgl_ai_kit::adaptor::login::private_dir(&logins).unwrap();
            }
            if let Some(name) = obstacle {
                std::fs::create_dir(logins.join(name)).unwrap();
            }
            let text = format!(
                "[seat-claude]\nlogins = \"{}\"\nkeep_transcripts = \"0d\"\n",
                logins.display()
            );
            std::fs::write(&host, text).unwrap();

            let looked = Config::look(&host, &Default::default()).unwrap();
            assert_eq!(logins.exists(), made);
            let there = std::fs::read_dir(&logins).map_or(0, Iterator::count);
            assert_eq!(there, usize::from(obstacle.is_some()), "{obstacle:?}");
            let time = looked.keep_transcripts.time;
            let list = checks(Ok(looked));
            let check = check_of(&list, "transcripts");
            let (level, detail) = match obstacle {
                Some(_) => (HealthLevel::Warn, "skipped: cannot write .keep_transcripts"),
                None => (HealthLevel::Ok, "kept for 0d"),
            };
            assert_eq!(check.level, level, "{check:?}");
            assert!(check.detail.contains(detail), "{check:?}");
            // A command finds the same.
            let loaded = Config::load(&host, &Default::default()).unwrap();
            assert_eq!(loaded.keep_transcripts.time, time, "{obstacle:?}");
        }
    }

    /// Review of hgl-ai#8276: a saved time with a file flag cannot be replaced either. Only
    /// macOS lets a file's owner set one.
    #[cfg(target_os = "macos")]
    #[test]
    fn health_foresees_a_saved_time_that_a_file_flag_pins() {
        use std::os::unix::ffi::OsStrExt as _;

        for pin in [libc::UF_IMMUTABLE, libc::UF_APPEND] {
            let d = tempfile::tempdir().unwrap();
            let home = d.path().canonicalize().unwrap();
            let (host, logins) = (home.join("host.toml"), home.join("logins"));
            hgl_ai_kit::adaptor::login::private_dir(&logins).unwrap();
            let saved = logins.join(".keep_transcripts");
            write_private(&saved, "14d", 0o600);
            let text = format!(
                "[seat-claude]\nlogins = \"{}\"\nkeep_transcripts = \"0d\"\n",
                logins.display()
            );
            std::fs::write(&host, text).unwrap();
            let name = std::ffi::CString::new(saved.as_os_str().as_bytes()).unwrap();
            // SAFETY: the name is a valid NUL-terminated path.
            let flag = |flags| unsafe { libc::chflags(name.as_ptr(), flags) };

            assert_eq!(flag(pin), 0);
            let looked = Config::look(&host, &Default::default());
            let loaded = Config::load(&host, &Default::default());
            // Cleared before an assertion can fail, so that the directory can go.
            assert_eq!(flag(0), 0);

            assert_eq!(loaded.unwrap().keep_transcripts.time, None, "{pin}");
            assert_eq!(std::fs::read_to_string(&saved).unwrap(), "14d");
            let list = checks(looked);
            let check = check_of(&list, "transcripts");
            assert_eq!(check.level, hgl_ai_kit::way::Level::Warn, "{check:?}");
            assert!(check.detail.contains("the file is immutable"), "{check:?}");
        }
    }

    fn retention_case(
        root: &Path,
        written: &str,
        saved: Option<&str>,
        ended: &str,
        removed: bool,
    ) -> Check {
        let logins = root.join("logins");
        let login = logins.join("claude-a");
        let transcript = login
            .join("sessions/.ended")
            .join(format!("worker.impl.demo.12.2.{ended}"))
            .join("projects/transcript.jsonl");
        hgl_ai_kit::adaptor::login::private_dir(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{}\n").unwrap();
        if let Some(text) = saved {
            write_private(&logins.join(".keep_transcripts"), text, 0o600);
        }
        let cfg = Config::resolve(
            &crate::claude::Settings {
                logins: Some(logins.to_string_lossy().into_owned()),
                program: Some("/nonexistent/claude".into()),
                host: Some("h".into()),
                keep_transcripts: Some(json!(written)),
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-21T00:00:00Z")
            .unwrap()
            .to_utc();
        expire(&cfg, &login, now);
        assert_eq!(transcript.exists(), !removed, "{written}, {saved:?}");
        checks(Ok(cfg))
            .into_iter()
            .find(|check| check.name == "transcripts")
            .unwrap()
    }

    fn write_private(path: &Path, contents: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn health_reports_missing_and_clean_login_directories() {
        use hgl_ai_kit::adaptor::login::private_dir;
        use hgl_ai_kit::way::Level as HealthLevel;

        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());

        let missing = checks(Ok(c.clone()));
        let logins = check_of(&missing, "logins");
        assert_eq!(logins.level, HealthLevel::Warn, "{logins:?}");
        assert_eq!(logins.detail, "no login yet");
        assert!(missing.iter().all(|ch| ch.name != "login-leftovers"));

        let a = c.logins.create("claude-a").unwrap();
        let b = c.logins.create("claude-b").unwrap();
        // Signed-out account (no primary .credentials.json) is excluded from healthy count.
        let _signed_out = c.logins.create("claude-signed-out").unwrap();
        write_private(
            &a.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"secret-a"}}"#,
            0o600,
        );
        write_private(&a.join(".claude.json"), "{}", 0o600);
        write_private(
            &b.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"secret-b"}}"#,
            0o600,
        );
        // Dot-prefixed root metadata, empty .ending, and non-UUID sign-in.backup stay clean.
        std::fs::write(c.logins.root.join(".keep_transcripts"), "14d").unwrap();
        let binding_dir = a.join("sessions/worker.impl.demo.12.2");
        private_dir(&binding_dir).unwrap();
        write_private(&binding_dir.join(".credentials.json"), "{}", 0o600);
        private_dir(&a.join("sessions/.ending")).unwrap();
        private_dir(&a.join("sign-in.backup")).unwrap();

        let clean = checks(Ok(c));
        let logins = check_of(&clean, "logins");
        assert_eq!(logins.level, HealthLevel::Ok, "{logins:?}");
        assert!(logins.detail.contains("2 healthy accounts"), "{logins:?}");
        assert!(logins.detail.contains("1 signed out"), "{logins:?}");
        assert!(clean.iter().all(|ch| ch.name != "login-leftovers"));
    }

    #[test]
    fn health_fails_on_permissive_credential_and_login_dir_modes() {
        use hgl_ai_kit::way::Level as HealthLevel;
        use std::os::unix::fs::PermissionsExt as _;

        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let ok_dir = c.logins.create("claude-ok").unwrap();
        write_private(&ok_dir.join(".credentials.json"), "{}", 0o600);

        let bad_dir = c.logins.create("claude-bad").unwrap();
        let secret = "never-print-this-oauth-token";
        write_private(
            &bad_dir.join(".credentials.json"),
            &format!(r#"{{"claudeAiOauth":{{"accessToken":"{secret}"}}}}"#),
            0o644,
        );

        let out = checks(Ok(c.clone()));
        let logins = check_of(&out, "logins");
        assert_eq!(logins.level, HealthLevel::Fail, "{logins:?}");
        assert!(logins.detail.contains("1 healthy account"), "{logins:?}");
        assert!(
            logins.detail.contains("claude-bad/.credentials.json"),
            "{logins:?}"
        );
        assert!(logins.detail.contains("0644"), "{logins:?}");
        assert!(!logins.detail.contains(secret), "{logins:?}");
        let fix = logins.fix.as_deref().unwrap_or_default();
        assert!(fix.contains("0600"), "{logins:?}");
        assert!(!fix.contains(secret), "{logins:?}");

        // Tightening the file but loosening the login dir itself still fails.
        write_private(&bad_dir.join(".credentials.json"), "{}", 0o600);
        std::fs::set_permissions(&bad_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = checks(Ok(c.clone()));
        let logins = check_of(&out, "logins");
        assert_eq!(logins.level, HealthLevel::Fail, "{logins:?}");
        assert!(
            logins.detail.contains("claude-bad: mode 0755"),
            "{logins:?}"
        );

        // A non-0700 account dir such as 0500 also fails and is not counted as healthy.
        std::fs::set_permissions(&bad_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let out = checks(Ok(c));
        std::fs::set_permissions(&bad_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let logins = check_of(&out, "logins");
        assert_eq!(logins.level, HealthLevel::Fail, "{logins:?}");
        assert!(logins.detail.contains("1 healthy account"), "{logins:?}");
        assert!(
            logins
                .detail
                .contains("claude-bad: mode 0500 (expected 0700)"),
            "{logins:?}"
        );
    }

    #[test]
    fn health_fails_on_symlinked_login_dir_non_dir_entry_and_symlinked_credential() {
        use hgl_ai_kit::way::Level as HealthLevel;
        use std::os::unix::fs::symlink;

        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let real = c.logins.create("claude-real").unwrap();
        let target = d.path().join("outside");
        std::fs::create_dir(&target).unwrap();
        let secret_file = target.join("cred.json");
        let secret = "do-not-leak-linked-token";
        write_private(&secret_file, secret, 0o600);

        symlink(&target, c.logins.root.join("claude-link")).unwrap();
        write_private(&c.logins.root.join("stray-file"), "x", 0o600);
        symlink(&secret_file, real.join(".credentials.json")).unwrap();

        let out = checks(Ok(c));
        let logins = check_of(&out, "logins");
        assert_eq!(logins.level, HealthLevel::Fail, "{logins:?}");
        assert!(logins.detail.contains("0 healthy accounts"), "{logins:?}");
        assert!(logins.detail.contains("claude-link: symlink"), "{logins:?}");
        assert!(
            logins.detail.contains("stray-file: not a directory"),
            "{logins:?}"
        );
        assert!(
            logins
                .detail
                .contains("claude-real/.credentials.json: symlink"),
            "{logins:?}"
        );
        assert!(!logins.detail.contains(secret), "{logins:?}");
        assert!(logins.fix.is_some(), "{logins:?}");
    }

    #[test]
    fn health_checks_credential_files_inside_staging_directories() {
        use hgl_ai_kit::adaptor::login::private_dir;
        use hgl_ai_kit::way::Level as HealthLevel;
        use std::os::unix::fs::symlink;

        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let login = c.logins.create("claude-a").unwrap();
        write_private(&login.join(".credentials.json"), "{}", 0o600);

        let renewal_dir = login.join("renewal");
        private_dir(&renewal_dir).unwrap();
        let secret = "staged-secret-never-printed";
        write_private(
            &renewal_dir.join(".credentials.json"),
            &format!(r#"{{"claudeAiOauth":{{"accessToken":"{secret}"}}}}"#),
            0o644,
        );

        let offer_dir = login.join("renewal.offer");
        private_dir(&offer_dir).unwrap();
        let outside = d.path().join("outside-cred.json");
        write_private(&outside, secret, 0o600);
        symlink(&outside, offer_dir.join(".credentials.json")).unwrap();

        let out = checks(Ok(c));
        let logins = check_of(&out, "logins");
        assert_eq!(logins.level, HealthLevel::Fail, "{logins:?}");
        assert!(logins.detail.contains("0 healthy accounts"), "{logins:?}");
        assert!(
            logins
                .detail
                .contains("claude-a/renewal/.credentials.json: mode 0644"),
            "{logins:?}"
        );
        assert!(
            logins
                .detail
                .contains("claude-a/renewal.offer/.credentials.json: symlink"),
            "{logins:?}"
        );
        assert!(!logins.detail.contains(secret), "{logins:?}");

        let leftovers = check_of(&out, "login-leftovers");
        assert_eq!(leftovers.level, HealthLevel::Warn, "{leftovers:?}");
        let fix = leftovers.fix.as_deref().unwrap_or_default();
        assert!(fix.contains("seat-claude usage"), "{leftovers:?}");
        assert!(
            fix.contains("never delete renewal or renewal.offer directly"),
            "{leftovers:?}"
        );
    }

    #[test]
    fn health_warns_on_leftover_ending_and_stale_temp_directories() {
        use hgl_ai_kit::adaptor::login::private_dir;
        use hgl_ai_kit::way::Level as HealthLevel;
        use std::os::unix::fs::symlink;

        assert_eq!(safe_name("bad\nname"), r"bad\nname");

        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let login = c.logins.create("claude-a").unwrap();
        write_private(&login.join(".credentials.json"), "{}", 0o600);

        // Active renewal and active staged sign-in are not reported as leftovers.
        let held = renewal::Held::lock(&login).unwrap();
        private_dir(&login.join("renewal")).unwrap();
        let staged = renewal::Staged::new(&login).unwrap();
        let active_out = checks(Ok(c.clone()));
        assert!(active_out.iter().all(|ch| ch.name != "login-leftovers"));
        drop(staged);
        drop(held);

        let stale_uuid = "12345678-1234-4123-8123-123456789abc";
        private_dir(&login.join("sessions/.ending/worker.impl.demo.12.1")).unwrap();
        private_dir(&login.join(format!("sign-in.{stale_uuid}"))).unwrap();

        let binding_dir = login.join("sessions/worker.impl.demo.12.2");
        let imported = binding_dir.join("projects/imported");
        private_dir(&imported).unwrap();
        write_private(&imported.join(format!(".hgl-tmp-{stale_uuid}")), "x", 0o600);
        // Arbitrary worker-named .hgl-tmp-* files are never echoed into health output.
        write_private(
            &binding_dir.join(".hgl-tmp-worker-secret-token"),
            "x",
            0o600,
        );
        // Symlinked projects/imported inside another binding is never followed.
        let linked_binding = login.join("sessions/worker.impl.demo.12.3");
        private_dir(&linked_binding.join("projects")).unwrap();
        symlink(&imported, linked_binding.join("projects/imported")).unwrap();

        let out = checks(Ok(c));
        let logins = check_of(&out, "logins");
        assert_eq!(logins.level, HealthLevel::Ok, "{logins:?}");
        assert!(logins.detail.contains("1 healthy account"), "{logins:?}");

        let leftovers = check_of(&out, "login-leftovers");
        assert_eq!(leftovers.level, HealthLevel::Warn, "{leftovers:?}");
        assert!(
            leftovers.detail.contains("claude-a/sessions/.ending"),
            "{leftovers:?}"
        );
        assert!(
            leftovers.detail.contains("claude-a/renewal"),
            "{leftovers:?}"
        );
        assert!(
            leftovers
                .detail
                .contains(&format!("claude-a/sign-in.{stale_uuid}")),
            "{leftovers:?}"
        );
        assert!(
            leftovers.detail.contains(
                "claude-a/sessions/worker.impl.demo.12.2/projects/imported (1 leftover import temp file)"
            ),
            "{leftovers:?}"
        );
        assert!(
            !leftovers.detail.contains("worker.impl.demo.12.3"),
            "{leftovers:?}"
        );
        assert!(
            !leftovers.detail.contains("worker-secret-token"),
            "{leftovers:?}"
        );
        assert!(
            !leftovers.detail.contains(&format!(".hgl-tmp-{stale_uuid}")),
            "{leftovers:?}"
        );
        let fix = leftovers.fix.as_deref().unwrap_or_default();
        assert!(fix.contains("seat-claude usage"), "{leftovers:?}");
        assert!(
            fix.contains("never delete renewal or renewal.offer directly"),
            "{leftovers:?}"
        );
        assert!(
            fix.contains("next intentional seat-claude login"),
            "{leftovers:?}"
        );
        assert!(
            fix.contains("ensure no forget or import is running"),
            "{leftovers:?}"
        );
        assert!(fix.contains(".ending or .hgl-tmp"), "{leftovers:?}");
    }

    #[test]
    fn health_handles_staging_symlinks_unknown_locks_and_unreadable_import_dirs() {
        use hgl_ai_kit::adaptor::login::private_dir;
        use hgl_ai_kit::way::Level as HealthLevel;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let login = c.logins.create("claude-a").unwrap();
        write_private(&login.join(".credentials.json"), "{}", 0o600);

        // A canonical sign-in.<uuid> symlink must be reported as a symlink without opening
        // or locking any .renewal.lock in its target directory.
        let outside = d.path().join("outside-stage");
        private_dir(&outside).unwrap();
        let _outside_held = renewal::Held::lock(&outside).unwrap();
        let link_uuid = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        symlink(&outside, login.join(format!("sign-in.{link_uuid}"))).unwrap();

        // A symlinked (unopenable with O_NOFOLLOW) lock reports unknown rather than unlocked.
        private_dir(&login.join("renewal")).unwrap();
        let target_lock = d.path().join("target.lock");
        write_private(&target_lock, "", 0o600);
        symlink(&target_lock, login.join(".renewal.lock")).unwrap();

        let stage_uuid = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let stage_dir = login.join(format!("sign-in.{stage_uuid}"));
        private_dir(&stage_dir).unwrap();
        symlink(&target_lock, stage_dir.join(".renewal.lock")).unwrap();

        // An unreadable projects/imported directory surfaces a warning instead of silent skip,
        // and a write-only .renewal.lock (0200) reports unknown lock status rather than unlocked.
        let imported = login.join("sessions/worker.impl.demo.12.2/projects/imported");
        private_dir(&imported).unwrap();
        let wo_login = c.logins.create("claude-wo").unwrap();
        write_private(&wo_login.join(".credentials.json"), "{}", 0o600);
        private_dir(&wo_login.join("renewal")).unwrap();
        // SAFETY: geteuid has no preconditions.
        let non_root = unsafe { libc::geteuid() } != 0;
        if non_root {
            std::fs::set_permissions(&imported, std::fs::Permissions::from_mode(0o300)).unwrap();
            write_private(&wo_login.join(".renewal.lock"), "", 0o200);
        }

        let out = checks(Ok(c));
        if non_root {
            std::fs::set_permissions(&imported, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(
                wo_login.join(".renewal.lock"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }

        let logins = check_of(&out, "logins");
        assert_eq!(logins.level, HealthLevel::Fail, "{logins:?}");
        assert!(
            logins
                .detail
                .contains(&format!("claude-a/sign-in.{link_uuid}: symlink")),
            "{logins:?}"
        );

        let leftovers = check_of(&out, "login-leftovers");
        assert_eq!(leftovers.level, HealthLevel::Warn, "{leftovers:?}");
        assert!(
            leftovers
                .detail
                .contains("claude-a/renewal (renewal lock status unknown:"),
            "{leftovers:?}"
        );
        assert!(
            leftovers.detail.contains(&format!(
                "claude-a/sign-in.{stage_uuid} (sign-in lock status unknown:"
            )),
            "{leftovers:?}"
        );
        assert!(
            !leftovers.detail.contains("stale sign-in directory"),
            "{leftovers:?}"
        );
        let fix = leftovers.fix.as_deref().unwrap_or_default();
        assert!(
            fix.contains("never delete renewal or renewal.offer directly"),
            "{leftovers:?}"
        );
        assert!(fix.contains("check lock file permissions"), "{leftovers:?}");
        if non_root {
            assert!(
                !leftovers.detail.contains("interrupted renewal directory"),
                "{leftovers:?}"
            );
            assert!(
                leftovers
                    .detail
                    .contains("claude-wo/renewal (renewal lock status unknown:"),
                "{leftovers:?}"
            );
            assert!(
                leftovers.detail.contains(
                    "claude-a/sessions/worker.impl.demo.12.2/projects/imported: cannot read"
                ),
                "{leftovers:?}"
            );
        }
    }

    #[test]
    fn health_retains_parent_sign_in_lock_guard_across_child_probe_handoff() {
        use hgl_ai_kit::adaptor::login::private_dir;
        use rustix::fs::CWD;
        use std::os::fd::AsFd as _;

        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let login = c.logins.create("claude-a").unwrap();
        write_private(&login.join(".credentials.json"), "{}", 0o600);

        let stage_uuid = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
        let stage_name = format!("sign-in.{stage_uuid}");
        let stage_dir = login.join(&stage_name);
        private_dir(&stage_dir).unwrap();

        // 1. Mid-creation handoff: parent `.sign-in.lock` is held and child `.renewal.lock`
        // does not exist yet. Health must treat the stage as active, not stale.
        let parent_lock_path = login.join(".sign-in.lock");
        let parent_lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&parent_lock_path)
            .unwrap();
        parent_lock.lock().unwrap();

        let mid = checks(Ok(c.clone()));
        assert!(mid.iter().all(|ch| ch.name != "login-leftovers"), "{mid:?}");

        // 2. Prove the parent retry is acquired before the child probe and its shared
        // guard stays held during the child probe when `.sign-in.lock` was initially absent.
        drop(parent_lock);
        let login_fd = open_dir_nofollow(CWD, &login).unwrap();
        let stage_fd = open_dir_nofollow(login_fd.as_fd(), Path::new(&stage_name)).unwrap();
        let initial = LockProbe::Unlocked { _guard: None };
        let mut parent_guard_held_during_child = false;
        let state = classify_staged_sign_in(login_fd.as_fd(), stage_fd.as_fd(), &initial, |fd| {
            let probe_ex = std::fs::OpenOptions::new()
                .write(true)
                .open(&parent_lock_path)
                .unwrap();
            parent_guard_held_during_child =
                matches!(probe_ex.try_lock(), Err(std::fs::TryLockError::WouldBlock));
            probe_lock_at(fd, ".renewal.lock")
        });
        assert!(parent_guard_held_during_child);
        assert!(matches!(state, StageLockState::Stale));

        // 3. Post-handoff: parent `.sign-in.lock` is unlocked while child `.renewal.lock`
        // is held. Both the direct handoff helper and full `checks()` treat it as active.
        let child_held = renewal::Held::lock(&stage_dir).unwrap();
        let post_state =
            classify_staged_sign_in(login_fd.as_fd(), stage_fd.as_fd(), &initial, |fd| {
                probe_lock_at(fd, ".renewal.lock")
            });
        assert!(matches!(post_state, StageLockState::Active));
        let post = checks(Ok(c.clone()));
        assert!(
            post.iter().all(|ch| ch.name != "login-leftovers"),
            "{post:?}"
        );

        // 4. Once child lock is released, the abandoned stage is reported as stale.
        drop(child_held);
        let after = checks(Ok(c));
        let leftovers = check_of(&after, "login-leftovers");
        assert!(
            leftovers
                .detail
                .contains(&format!("claude-a/{stage_name} (stale sign-in directory)")),
            "{leftovers:?}"
        );
    }

    #[test]
    fn health_selects_login_fix_for_entry_mode_both_and_ordinary_leftovers() {
        use hgl_ai_kit::adaptor::login::private_dir;
        use hgl_ai_kit::way::Level as HealthLevel;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        // Entry issue alone selects FIX_ENTRY with ordered messages.
        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let a = c.logins.create("claude-a").unwrap();
        let outside = d.path().join("outside");
        write_private(&outside, "{}", 0o600);
        symlink(&outside, a.join(".credentials.json")).unwrap();
        write_private(&c.logins.root.join("claude-b"), "x", 0o600);

        let out = checks(Ok(c));
        let logins = check_of(&out, "logins");
        assert_eq!(logins.level, HealthLevel::Fail, "{logins:?}");
        assert_eq!(logins.fix.as_deref(), Some(FIX_ENTRY), "{logins:?}");
        let expected_entry = "0 healthy accounts; \
            claude-a/.credentials.json: symlink; claude-b: not a directory";
        assert_eq!(logins.detail, expected_entry);
        assert!(out.iter().all(|ch| ch.name != "login-leftovers"), "{out:?}");

        // Mode issue alone selects FIX_MODE with ordered messages.
        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let a = c.logins.create("claude-a").unwrap();
        write_private(&a.join(".credentials.json"), "{}", 0o644);
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = checks(Ok(c));
        let logins = check_of(&out, "logins");
        assert_eq!(logins.level, HealthLevel::Fail, "{logins:?}");
        assert_eq!(logins.fix.as_deref(), Some(FIX_MODE), "{logins:?}");
        let expected_mode = "0 healthy accounts; claude-a: mode 0755 (expected 0700); \
            claude-a/.credentials.json: mode 0644 is group/world-accessible";
        assert_eq!(logins.detail, expected_mode);
        assert!(out.iter().all(|ch| ch.name != "login-leftovers"), "{out:?}");

        // Entry and mode issues together select FIX_BOTH with ordered messages.
        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let a = c.logins.create("claude-a").unwrap();
        write_private(&a.join(".credentials.json"), "{}", 0o644);
        let outside = d.path().join("outside");
        write_private(&outside, "{}", 0o600);
        symlink(&outside, a.join(".claude.json")).unwrap();
        write_private(&c.logins.root.join("claude-b"), "x", 0o600);

        let out = checks(Ok(c));
        let logins = check_of(&out, "logins");
        assert_eq!(logins.level, HealthLevel::Fail, "{logins:?}");
        assert_eq!(logins.fix.as_deref(), Some(FIX_BOTH), "{logins:?}");
        let expected_both = "0 healthy accounts; \
            claude-a/.credentials.json: mode 0644 is group/world-accessible; \
            claude-a/.claude.json: symlink; claude-b: not a directory";
        assert_eq!(logins.detail, expected_both);
        assert!(out.iter().all(|ch| ch.name != "login-leftovers"), "{out:?}");

        // Ordinary leftovers alone keep logins Ok and warn with the ordinary leftover remedy.
        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let a = c.logins.create("claude-a").unwrap();
        write_private(&a.join(".credentials.json"), "{}", 0o600);
        let tmp_uuid = "12345678-1234-4123-8123-123456789abc";
        write_private(&a.join("renewal"), "x", 0o600);
        write_private(&a.join(format!(".hgl-tmp-{tmp_uuid}")), "x", 0o600);
        private_dir(&a.join("sessions/.ending/worker.impl.demo.12.1")).unwrap();
        write_private(&a.join(format!("sessions/.hgl-tmp-{tmp_uuid}")), "x", 0o600);

        let out = checks(Ok(c));
        let logins = check_of(&out, "logins");
        assert_eq!(logins.level, HealthLevel::Ok, "{logins:?}");
        let expected_ok = "the logins' directory is there (1 healthy account)";
        assert_eq!(logins.detail, expected_ok);
        let leftovers = check_of(&out, "login-leftovers");
        assert_eq!(leftovers.level, HealthLevel::Warn, "{leftovers:?}");
        let expected_leftovers = "claude-a/renewal: not a directory; \
            claude-a (1 leftover temp entry); \
            claude-a/sessions/.ending (1 leftover entry); \
            claude-a/sessions (1 leftover temp entry)";
        assert_eq!(leftovers.detail, expected_leftovers);
        let expected_fix = "ensure no forget or import is running, then inspect and remove \
            leftover .ending or .hgl-tmp entries";
        assert_eq!(leftovers.fix.as_deref(), Some(expected_fix));
    }

    #[test]
    fn health_reports_cleanup_and_drain_timeouts_and_writes_nothing() {
        use hgl_ai_kit::way::{Level as HealthLevel, any_fail};

        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let root = home.join("logins");
        let host = home.join("host.toml");
        let ctx = Ctx {
            env: [("HOME".into(), home.clone().into())].into(),
            host_file: Some(host.clone()),
            ..Default::default()
        };
        let write = |extra: &str| {
            std::fs::write(
                &host,
                format!("[seat-claude]\nlogins = \"{}\"\n{extra}\n", root.display()),
            )
            .unwrap();
        };

        // Defaults: reported in `settings` with no writes.
        write("");
        let got = SeatClaude::default().checks(&ctx);
        assert!(!any_fail(&got), "{got:?}");
        let settings = check_of(&got, "settings");
        assert_eq!(settings.level, HealthLevel::Ok);
        let want = "usage_timeout 120s, login_timeout 900s, cleanup_timeout 5s, drain_timeout 2s";
        assert!(settings.detail.contains(want), "{}", settings.detail);
        assert!(!root.exists());

        // Valid overrides: `health` reads them without creating `logins`.
        write("cleanup_timeout = \"9s\"\ndrain_timeout = \"4s\"");
        let got = SeatClaude::default().checks(&ctx);
        let settings = check_of(&got, "settings");
        assert_eq!(settings.level, HealthLevel::Ok);
        let expected = "cleanup_timeout 9s, drain_timeout 4s";
        assert!(settings.detail.contains(expected), "{}", settings.detail);
        assert!(!root.exists());

        // Persist the good overrides via a normal command load, then introduce bad/zero values.
        let loaded = Config::load(&host, &ctx).unwrap();
        assert_eq!(loaded.cleanup().gone, std::time::Duration::from_secs(9));
        assert_eq!(loaded.cleanup().drain, std::time::Duration::from_secs(4));

        write("cleanup_timeout = \"0s\"\ndrain_timeout = \"soon\"");
        let got = SeatClaude::default().checks(&ctx);
        assert!(!any_fail(&got), "{got:?}");
        let settings = check_of(&got, "settings");
        assert_eq!(settings.level, HealthLevel::Warn);
        for part in [
            "cleanup_timeout: must be greater than 0s",
            "drain_timeout: not a duration",
            "In force: usage_timeout 120s, login_timeout 900s, cleanup_timeout 9s, drain_timeout 4s",
        ] {
            assert!(
                settings.detail.contains(part),
                "{}: {part}",
                settings.detail
            );
        }
    }

    #[test]
    fn health_reports_usage_and_login_timeouts_and_warns_on_fallback() {
        use hgl_ai_kit::way::{Level as HealthLevel, any_fail};

        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let root = home.join("logins");
        let host = home.join("host.toml");
        let ctx = Ctx {
            env: [("HOME".into(), home.clone().into())].into(),
            host_file: Some(host.clone()),
            ..Default::default()
        };
        let write = |extra: &str| {
            let dir = root.display();
            let text = format!("[seat-claude]\nlogins = \"{dir}\"\n{extra}\n");
            std::fs::write(&host, text).unwrap();
        };

        // Valid overrides: `health` reports both without creating `logins`.
        write("usage_timeout = \"45s\"\nlogin_timeout = \"10m\"");
        let got = SeatClaude::default().checks(&ctx);
        assert!(!any_fail(&got), "{got:?}");
        let settings = check_of(&got, "settings");
        assert_eq!(settings.level, HealthLevel::Ok);
        let want = "usage_timeout 45s, login_timeout 600s, cleanup_timeout 5s, drain_timeout 2s";
        assert!(settings.detail.contains(want), "{}", settings.detail);
        assert!(!root.exists());

        // Persist the good overrides via a normal command load, then introduce bad/zero values.
        let loaded = Config::load(&host, &ctx).unwrap();
        assert_eq!(loaded.usage_timeout(), std::time::Duration::from_secs(45));
        assert_eq!(loaded.login_timeout(), std::time::Duration::from_secs(600));

        write("usage_timeout = \"0s\"\nlogin_timeout = \"soon\"");
        let got = SeatClaude::default().checks(&ctx);
        assert!(!any_fail(&got), "{got:?}");
        let settings = check_of(&got, "settings");
        assert_eq!(settings.level, HealthLevel::Warn);
        for part in [
            "usage_timeout: must be greater than 0s",
            "login_timeout: not a duration",
            "In force: usage_timeout 45s, login_timeout 600s, cleanup_timeout 5s, drain_timeout 2s",
        ] {
            assert!(
                settings.detail.contains(part),
                "{}: {part}",
                settings.detail
            );
        }
    }
}
