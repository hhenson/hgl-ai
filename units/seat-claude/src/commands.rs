//! The commands that answer with one JSON value, through the kit's `command::run`:
//! describe, usage, export, accepts, import, where, forget and health. `run` and
//! `login` write lines before their result: `main` runs them itself.
//!
//! A usage error (exit 2, no result) is found before the kit runs ([`usage`]): the
//! kit has no exit 2.

use std::path::{Path, PathBuf};

use anyhow::anyhow;
use hgl_ai_kit::command::{Command, Ctx, Done, WithValue};
use hgl_ai_kit::way::Check;
use serde_json::{Value, json};

use crate::claude::session::{self, Level};
use crate::claude::{Config, LOGIN_DIR, RUNTIME, UNIT, VARIABLE};
use crate::shared::binding::{Binding, account_ok, model_ok};
use crate::shared::login::{LoginError, binding_dir};

/// The levels of a handover that this adaptor's own tests prove on the real CLI, each
/// for a pair of models: none until #2450 probes them.
pub const PROVEN: &[(&str, &str, &str)] = &[];

/// The verbs of the kit's run, and what each takes.
pub const VERBS: &[&str] = &[
    "describe", "usage", "export", "accepts", "import", "where", "forget", "health",
];

pub struct SeatClaude;

impl Command for SeatClaude {
    fn unit(&self) -> &str {
        UNIT
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        checks(ctx)
    }

    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        // The arguments are checked here too, for a caller of the kit's `Command` alone.
        usage(ctx).map_err(|why| refuse(None, why))?;
        let cfg = config(ctx)?;
        let req = ctx.request.clone().unwrap_or(Value::Null);
        let value = match ctx.args.first().map(String::as_str) {
            Some("describe") => describe(&cfg)?,
            Some("usage") => match usage_account(&ctx.args[1..]) {
                Some(account) => usage_of(&cfg, account)?,
                None => return Err(refuse(None, USAGE_USAGE)),
            },
            Some("export") => export(&cfg, &req)?,
            Some("accepts") => accepts(&req)?,
            Some("import") => import(&cfg, &req)?,
            Some("where") => where_(&cfg, &req)?,
            Some("forget") => forget(&cfg, &req)?,
            other => return Err(anyhow!("not a command: {other:?}")),
        };
        let text = value.to_string();
        Ok(Done::new(value, text))
    }
}

pub fn config(ctx: &Ctx) -> anyhow::Result<Config> {
    Config::load(&ctx.host_file()?)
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
        "login" => {
            account()?;
            need("by")
        }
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
    Ok(describe_value(Some(&version), LOGIN_DIR, PROVEN))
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
        dir: &login,
        timeout: cfg.usage_timeout,
    };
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
    use std::io::Read as _;
    let f = std::fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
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
    let login = login_of(cfg, str_of(req, "account"), Some("no-login"))?;
    let dir = session::prepare(&login, &b)
        .map_err(|e| refuse(None, format!("the binding's directory: {e}")))?;
    debug_assert_eq!(dir, binding_dir(&login, &b));
    Ok(json!({ "dir": dir.to_string_lossy() }))
}

fn forget(cfg: &Config, req: &Value) -> anyhow::Result<Value> {
    let b = binding_of(req)?;
    let login = login_of(cfg, str_of(req, "account"), Some("no-login"))?;
    let forgotten =
        session::forget(&login, &b).map_err(|e| refuse(None, format!("forgetting: {e}")))?;
    Ok(json!({ "forgotten": forgotten }))
}

fn checks(ctx: &Ctx) -> Vec<Check> {
    let cfg = match config(ctx) {
        Ok(c) => c,
        Err(e) => {
            return vec![Check::fail(
                "settings",
                format!("{e:#}"),
                format!("correct [{UNIT}] of the host file"),
            )];
        }
    };
    let mut out = vec![Check::ok("settings", format!("[{UNIT}] reads"))];
    let spec = crate::shared::proc::CmdSpec {
        program: cfg.program.clone(),
        args: Vec::new(),
        env: Vec::new(),
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        input: Vec::new(),
    };
    out.push(match crate::shared::proc::missing_program(&spec) {
        None => Check::ok("cli", format!("{} is there", cfg.program.display())),
        Some(why) => Check::warn("cli", why, "install Claude Code, or set program"),
    });
    out.push(if LOGIN_DIR {
        Check::ok("login-dir", format!("{VARIABLE} places each login"))
    } else {
        Check::warn(
            "login-dir",
            "a login directory of its own needs Linux on this adaptor",
            "serve one login on this host",
        )
    });
    out.push(match std::fs::symlink_metadata(&cfg.logins.root) {
        Ok(m) if m.is_dir() => Check::ok("logins", "the logins' directory is there"),
        Ok(_) => Check::fail(
            "logins",
            "the logins' path is not a directory",
            "set logins to a directory",
        ),
        Err(_) => Check::warn("logins", "no login yet", "seat-claude login"),
    });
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
        Config::resolve(&crate::claude::Settings {
            logins: Some(root.join("logins").to_string_lossy().into_owned()),
            program: Some("/nonexistent/claude".into()),
            host: Some("h".into()),
            ..Default::default()
        })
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
        let e = SeatClaude.run(&ctx(&["usage"], None)).unwrap_err();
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
            describe_value(None, LOGIN_DIR, PROVEN)["login_dir"]["available"],
            cfg!(target_os = "linux")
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

    /// Item 9 of the #2416 ruling: where and forget refuse a seat that is a control seat
    /// alone, and name the login that is missing.
    #[test]
    fn where_and_forget_refuse_a_control_seat_alone() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        cfg.logins.create("claude-a").unwrap();
        let control = json!({"account": "claude-a",
                             "binding": binding(json!({"kind": "control", "name": "controller"}))});
        for f in [where_, forget] {
            let e = f(&cfg, &control).unwrap_err();
            let v = &e.downcast_ref::<WithValue>().unwrap().value;
            assert!(
                v["error"]
                    .as_str()
                    .unwrap()
                    .contains("a control seat alone"),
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
}
