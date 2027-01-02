//! `run` (cmd.seat.run.v1): one headless Kimi print-mode run under an account's
//! login, in a binding's own directory. Every call that gets past usage writes
//! exactly one result line, last; one that lacks what it needs (item 23 of the
//! #2416 ruling: `--account`, `--serves` or the binding) is refused as
//! `cannot-start`, exit 1, before any process starts.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::command::{TurnInput, check_prompt, command};
use super::parser::{Parser, limit_line};
use super::session::{self, Tag};
use super::{Config, KIMI_CODE_HOME, SECRET_KEYS, UNATTENDED, auth, renewal};
use hgl_ai_kit::adaptor::binding::{Binding, account_ok, model_ok};
use hgl_ai_kit::adaptor::capture::Capture;
use hgl_ai_kit::adaptor::kept::{self, Kept};
use hgl_ai_kit::adaptor::login::LoginError;
use hgl_ai_kit::adaptor::proc::{self, Ended};
use hgl_ai_kit::adaptor::turn::{Parsed, ended};

/// The longest prompt read from stdin before [`check_prompt`] enforces Kimi's 100 KiB limit.
pub const MAX_PROMPT: usize = super::command::MAX_PROMPT;

pub fn read_prompt(stdin: &mut dyn std::io::BufRead) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut prompt = Vec::new();
    stdin
        .take(MAX_PROMPT as u64 + 1)
        .read_to_end(&mut prompt)
        .map_err(|e| format!("reading the prompt: {e}"))?;
    check_prompt(&prompt).map_err(str::to_owned)?;
    Ok(prompt)
}

/// The arguments, as given; what is missing is the refusal's, not a usage error.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Args {
    pub account: Option<String>,
    pub serves: Option<String>,
    pub binding: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub resume: Option<String>,
    pub writable: Vec<PathBuf>,
    pub capture: bool,
}

/// The arguments are not a run's: a result that cannot start (cmd.seat.run.v1 has no
/// exit 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage(pub String);

impl Args {
    pub fn parse(args: &[String]) -> Result<Self, Usage> {
        let mut a = Args::default();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
                _ => (arg.as_str(), None),
            };
            if flag == "--capture" && inline.is_none() {
                a.capture = true;
                continue;
            }
            let mut value = || {
                inline
                    .clone()
                    .or_else(|| it.next().cloned())
                    .ok_or_else(|| Usage(format!("{flag} needs a value")))
            };
            match flag {
                "--account" => a.account = Some(value()?),
                "--serves" => a.serves = Some(value()?),
                "--binding" => a.binding = Some(value()?.into()),
                "--cwd" => a.cwd = Some(value()?.into()),
                "--model" => a.model = Some(value()?),
                "--effort" => a.effort = Some(value()?),
                "--resume" => a.resume = Some(value()?),
                "--writable" => a.writable.push(value()?.into()),
                // The kit's global options mean nothing here, and are no usage error.
                "--json" if inline.is_none() => {}
                _ => return Err(Usage(format!("unknown argument {arg}"))),
            }
        }
        Ok(a)
    }
}

/// What a run needs, checked.
#[derive(Debug, Clone)]
pub struct Ready {
    pub login: PathBuf,
    pub kept: Kept,
    pub binding: Binding,
    pub cwd: PathBuf,
    pub model: String,
    pub effort: Option<String>,
    pub resume: Option<String>,
    pub writable: Vec<PathBuf>,
    pub capture: bool,
}

/// Validate all arguments and the native Kimi login before starting a run.
pub fn check(cfg: &Config, a: &Args) -> Result<Ready, String> {
    let account = a
        .account
        .as_deref()
        .ok_or("run needs --account: the login it runs under")?;
    if !account_ok(account) {
        return Err(format!("--account {account}: not an account's name"));
    }
    let serves = a
        .serves
        .as_deref()
        .ok_or("run needs --serves: the worker or topic its session serves")?;
    let file = a
        .binding
        .as_deref()
        .ok_or("run needs --binding: the binding whose directory keeps the session")?;
    let binding = read_binding(file)?;
    if serves != binding.written() {
        return Err(format!(
            "--serves {serves} is not the binding's {}",
            binding.written()
        ));
    }
    let model = a.model.as_deref().ok_or("run needs --model")?;
    if !model_ok(model) {
        return Err(format!("--model {model}: not a model's name"));
    }
    if let Some(effort) = a.effort.as_deref()
        && !super::command::EFFORTS.contains(&effort)
    {
        return Err(format!(
            "--effort {effort}: expected one of {}",
            super::command::EFFORTS.join(", ")
        ));
    }
    let cwd = a.cwd.as_deref().ok_or("run needs --cwd")?;
    let cwd = cwd
        .canonicalize()
        .ok()
        .filter(|d| d.is_dir())
        .ok_or_else(|| format!("--cwd {}: no such directory", cwd.display()))?;
    let login_error = |e| match e {
        LoginError::Missing(_) => format!("no login for the account {account}"),
        e => format!("the login of {account}: {e}"),
    };
    let confined = is_confined(cfg);
    let login = match cfg.logins.checked(account) {
        Err(LoginError::Missing(_)) if !confined => cfg.checked(account),
        _ if cfg.account.as_deref() != Some(account) => {
            Err(LoginError::Missing(cfg.logins.dir(account)))
        }
        result => result,
    }
    .map_err(login_error)?;
    if !confined {
        cfg.check_login(account).map_err(login_error)?;
    }
    let dir = session::directory(&login, &binding).map_err(|e| e.to_string())?;
    let _held = session::claim(&login, &binding).map_err(|e| e.to_string())?;
    let mut cfg = cfg.clone();
    if let Ok(last) = kept::read(&dir.join(kept::FILE)) {
        cfg.kept.fall_back(last);
    }
    // A worker's sandbox lets it read its binding's copy alone, which `where` gave it.
    let home = match confined {
        true => dir.join(auth::NATIVE),
        false => cfg.home.join(auth::NATIVE),
    };
    if confined && !session::is_ready(&dir) {
        return Err(format!(
            "the login of {account} changed since `where` made the binding ready"
        ));
    }
    if !auth::signed_in(&home, cfg.managed()) {
        return Err(format!("the login of {account} is not signed in"));
    }
    Ok(Ready {
        login,
        kept: cfg.kept,
        binding,
        cwd,
        model: model.into(),
        effort: a.effort.clone(),
        resume: a.resume.clone(),
        writable: a.writable.clone(),
        capture: a.capture,
    })
}

/// Whether this run may not read the native login, as in cap's sandbox.
fn is_confined(cfg: &Config) -> bool {
    std::fs::File::open(cfg.home.join(auth::NATIVE).join(auth::CONFIG_FILE))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// The binding of `--binding FILE`, as `where` and `forget` take it.
pub fn read_binding(file: &Path) -> Result<Binding, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    // What is no regular file is refused at once: a FIFO would hold the command.
    let text = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(file)
        .and_then(|f| match f.metadata()?.is_file() {
            true => Ok(f),
            false => Err(std::io::Error::other("not a regular file")),
        })
        .map_err(|e| e.to_string())
        .and_then(|f| {
            hgl_ai_kit::command::read_bounded(f, "the binding", 1 << 16).map_err(|e| e.to_string())
        })
        .map_err(|e| format!("--binding {}: {e}", file.display()))?;
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| format!("--binding {}: not JSON: {e}", file.display()))?;
    Binding::from_value(&v).map_err(|e| format!("--binding {}: {e}", file.display()))
}

/// The result line of a run that cannot start.
pub fn cannot_start(why: &str) -> Value {
    not_started(&Ended::CannotStart(why.into()))
}

fn not_started(end: &Ended) -> Value {
    let mut m = Map::new();
    m.insert("line".into(), "result".into());
    m.insert("result_ok".into(), Value::Null);
    m.insert("ended".into(), ended(end));
    Value::Object(m)
}

/// Send progress as it arrives and return the success flag and final result to the kit.
/// A sign-in that the CLI renews reaches the login here, or from a sandbox by the next
/// `where`, `usage` or `forget` of the login ([`renewal`]).
pub async fn run(cfg: &Config, r: &Ready, prompt: &[u8], out: impl FnMut(&Value)) -> (bool, Value) {
    let ended = turn(cfg, r, prompt, out).await;
    drop(share(cfg, r).await);
    ended
}

/// `None`: in a sandbox, or it failed. The run then has its binding's copy.
async fn share<'a>(cfg: &'a Config, r: &'a Ready) -> Option<renewal::Held<'a>> {
    match renewal::settle(cfg, &r.login).await {
        Ok(held) => Some(held),
        Err(e) => {
            if e.kind() != std::io::ErrorKind::PermissionDenied {
                tracing::warn!("the login's sign-in: {e}");
            }
            None
        }
    }
}

async fn turn(
    cfg: &Config,
    r: &Ready,
    prompt: &[u8],
    mut out: impl FnMut(&Value),
) -> (bool, Value) {
    if let Err(why) = check_prompt(prompt) {
        return (false, cannot_start(why));
    }
    let cfg = &Config {
        kept: r.kept.clone(),
        ..cfg.clone()
    };
    let (held, resume) = match &r.resume {
        Some(s) => match session::resume(&r.login, &r.binding, s, &r.model, &r.cwd) {
            Ok((held, id)) => (session::ready(held), Some(id)),
            Err(refusal) => {
                return (
                    false,
                    cannot_start(&format!("--resume {s}: {}", refusal.error)),
                );
            }
        },
        None => (session::prepare(&r.login, &r.binding), None),
    };
    let dir = match held {
        Ok(held) => held,
        Err(e) => {
            return (
                false,
                cannot_start(&format!("the binding's directory: {e}")),
            );
        }
    };
    if let Some(shared) = share(cfg, r).await
        && let Err(e) = shared.place(&dir)
    {
        return (false, cannot_start(&format!("binding login: {e}")));
    }
    // Under the lock that the run keeps: while this command waited for the binding, another
    // can have signed the login out or in.
    if !session::is_ready(&dir) {
        return (
            false,
            cannot_start("the login changed since `where` made the binding ready"),
        );
    }
    if !auth::signed_in(&dir.join(auth::NATIVE), cfg.managed()) {
        return (false, cannot_start("the login is not signed in"));
    }
    let input = TurnInput {
        prompt,
        model: &r.model,
        effort: r.effort.as_deref(),
        resume: resume.as_deref(),
        cwd: &r.cwd,
        writable: &r.writable,
    };
    let mut spec = command(&cfg.program, &input, &cfg.env, cfg.cargo_home.as_deref());
    if !spec.env.iter().any(|(k, _)| k == "RUSTUP_HOME") {
        spec.env
            .push(("RUSTUP_HOME".into(), cfg.home.join(".rustup").into()));
    }
    spec.env
        .retain(|(key, _)| key != "HOME" && key != KIMI_CODE_HOME);
    spec.env.push(("HOME".into(), dir.to_path_buf().into()));
    spec.env
        .push((KIMI_CODE_HOME.into(), dir.join(auth::NATIVE).into()));

    let masker = proc::launch_masker(&spec, SECRET_KEYS);
    let marker = format!("seat-kimi-{}", uuid::Uuid::new_v4());

    let mut started = false;
    let mut saved = Ok(());
    let mut parser = Parser::new();
    let mut capture = Capture::new(r.capture);
    let mut usage = false;

    let ran = proc::run(&spec, UNATTENDED, &masker, cfg.limits, &marker, |line| {
        parser.line(line);
        super::capture::line(&mut capture, line);
        if !started
            && saved.is_ok()
            && let Some(id) = parser.session_id()
        {
            let tag = Tag {
                name: r.binding.session_name(&r.model),
                id: id.to_owned(),
                model: r.model.clone(),
                runtime_version: parser.stream_version().map(str::to_owned),
            };
            saved = session::save(&r.login, &r.binding, &dir, &tag);
            if saved.is_ok() {
                started = true;
                out(&json!({"line": "started", "session_id": id}));
            }
        }
        if !usage && let Some((i, o)) = parser.tokens() {
            usage = true;
            let mut m = Map::new();
            m.insert("line".into(), "usage".into());
            if let Some(i) = i {
                m.insert("input_tokens".into(), i.into());
            }
            if let Some(o) = o {
                m.insert("output_tokens".into(), o.into());
            }
            out(&Value::Object(m));
        }
    })
    .await;

    let stream_version = parser.stream_version().map(str::to_owned);
    let mut parsed = parser.finish(ran.ended.success(), &ran.stderr_tail);
    if parsed.quota || parsed.rate_limit {
        out(&Value::Object(limit_line(
            parsed.quota,
            parsed.rate_limit,
            parsed.resets.as_deref(),
        )));
    }
    if saved.is_ok()
        && let Some(id) = &parsed.session_id
    {
        let tag = Tag {
            name: r.binding.session_name(&r.model),
            id: id.clone(),
            model: r.model.clone(),
            runtime_version: stream_version,
        };
        saved = session::save(&r.login, &r.binding, &dir, &tag);
    }
    if let Err(e) = saved {
        parsed.session_id = None;
        parsed.result_ok = Some(false);
        let mut why = format!("saving the session tag: {e}");
        if let Some(error) = parsed.error {
            why.push_str(". ");
            why.push_str(&error);
        }
        parsed.error = Some(super::run_error(&why));
    }
    settle(&mut parsed, ran.reaped);
    let success = parsed.success(ran.ended.success());
    let mut result = parsed.fields();
    result.insert("line".into(), "result".into());
    result.insert("ended".into(), ended(&ran.ended));
    if r.capture {
        let written = serde_json::to_vec(&capture.finish())
            .map_err(std::io::Error::from)
            .and_then(|bytes| dir.write_capture(&bytes));
        match written {
            Ok(file) => {
                result.insert("capture".into(), file.to_string_lossy().into_owned().into());
            }
            Err(e) => tracing::warn!("writing the capture: {e}"),
        }
    }
    (success, Value::Object(result))
}

/// A run whose processes could not be verified to have ended is no success, whatever
/// the CLI said (#3020).
fn settle(parsed: &mut Parsed, reaped: bool) {
    if reaped {
        return;
    }
    let mut why = String::from("a process of the run may still be running");
    if let Some(error) = parsed.error.take() {
        why.push_str(". ");
        why.push_str(&error);
    }
    parsed.result_ok = Some(false);
    parsed.error = Some(super::run_error(&why));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(root: &Path) -> (Config, PathBuf, PathBuf) {
        let root = root.canonicalize().unwrap();
        crate::kimi::testing::sign_in_native(&root);

        let cwd = root.join("src");
        std::fs::create_dir(&cwd).unwrap();
        let binding = root.join("binding.json");
        std::fs::write(
            &binding,
            r#"{"seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},"number":1}"#,
        )
        .unwrap();
        let cfg = Config::resolve(
            &super::super::Settings {
                account: Some("kimi-a".into()),
                logins: Some(root.join("logins").to_string_lossy().into_owned()),
                program: Some("/nonexistent/kimi".into()),
                ..Default::default()
            },
            &hgl_ai_kit::command::Ctx {
                env: [("HOME".into(), root.into())].into(),
                ..Default::default()
            },
        )
        .unwrap();
        (cfg, binding, cwd)
    }

    /// Item 23 of comment 87457 on #2395: `run` refuses calls lacking `--account`,
    /// `--serves` or `--binding`, and unknown `--effort` (#2815).
    #[test]
    fn run_refuses_missing_account_serves_binding_or_bad_effort() {
        let d = tempfile::tempdir().unwrap();
        let (cfg, binding, cwd) = setup(d.path());
        let base = Args {
            account: Some("kimi-a".into()),
            serves: Some("impl-demo#12".into()),
            binding: Some(binding),
            cwd: Some(cwd),
            model: Some("kimi-code/k3.1-pro".into()),
            effort: Some("high".into()),
            resume: None,
            writable: Vec::new(),
            capture: false,
        };
        assert!(check(&cfg, &base).is_ok());

        let mut no_account = base.clone();
        no_account.account = None;
        assert!(check(&cfg, &no_account).unwrap_err().contains("--account"));

        let mut no_serves = base.clone();
        no_serves.serves = None;
        assert!(check(&cfg, &no_serves).unwrap_err().contains("--serves"));

        let mut no_binding = base.clone();
        no_binding.binding = None;
        assert!(check(&cfg, &no_binding).unwrap_err().contains("--binding"));

        let mut bad_effort = base;
        bad_effort.effort = Some("extreme".into());
        assert!(check(&cfg, &bad_effort).unwrap_err().contains("--effort"));
    }

    /// Between the first look and the launch the login can change. The run looks again once
    /// it holds the binding.
    #[tokio::test]
    async fn a_binding_that_lost_its_login_starts_no_run() {
        let d = tempfile::tempdir().unwrap();
        let (cfg, binding, cwd) = setup(d.path());
        let args = Args {
            account: Some("kimi-a".into()),
            serves: Some("impl-demo#12".into()),
            binding: Some(binding),
            cwd: Some(cwd),
            model: Some("kimi-code/k3".into()),
            ..Default::default()
        };
        let ready = check(&cfg, &args).unwrap();
        // As in a sandbox: the login's lock cannot be had.
        std::fs::create_dir(ready.login.join(".renewal.lock")).unwrap();
        let held = session::prepare(&ready.login, &ready.binding).unwrap();
        session::make_ready(&held).unwrap();
        session::end_ready(&held).unwrap();
        drop(held);
        let (ok, result) = run(&cfg, &ready, b"prompt", |_| {}).await;
        assert!(!ok);
        assert_eq!(result["ended"]["kind"], "cannot-start");
        let why = result["ended"]["why"].as_str().unwrap();
        assert!(why.contains("the login changed"), "{why}");
    }

    #[test]
    fn a_fifo_as_the_binding_is_refused_at_once() {
        let d = tempfile::tempdir().unwrap();
        let fifo = d.path().join("binding.json");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the name is a valid C string.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let why = read_binding(&fifo).unwrap_err();
        assert!(why.contains("not a regular file"), "{why}");
    }
}
