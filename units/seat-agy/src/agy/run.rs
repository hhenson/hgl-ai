//! `run` (cmd.seat.run.v1): one headless Agy run under an account's login, in a
//! binding's own directory. The parts are v2's (`run_agent`: the command, the process,
//! the parser and the capture, `crates/seats/src/adapter.rs`); written new: the
//! arguments, the login and binding, and the lines out.
//!
//! Every call that gets past its usage writes exactly one result line, last; one that
//! lacks what it needs (item 23 of the #2416 ruling: `--account`, `--serves` or the
//! binding) is refused as `cannot-start`, exit 1, before any process starts.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::command::{TurnInput, command};
use super::kept::{self, Kept};
use super::parser::{Parser, limit_line};
use super::session::{self, Tag};
use super::{Config, SECRET_KEYS, UNATTENDED, auth};
use hgl_ai_kit::adaptor::binding::{Binding, account_ok, model_ok};
use hgl_ai_kit::adaptor::capture::Capture;
use hgl_ai_kit::adaptor::login::LoginError;
use hgl_ai_kit::adaptor::proc::{self, Ended};
use hgl_ai_kit::adaptor::turn::{Parsed, ended};

/// The adaptor's allocation bound and configuration ceiling, in bytes.
pub const MAX_PROMPT: usize = 16 << 20;
/// Default byte limit for `[seat-agy] max_prompt` (160 KiB, headroom under
/// `agy` 1.6.7's ~192 KB user-input truncation; #8674, #8727).
pub const DEFAULT_MAX_PROMPT: usize = 160 << 10;

pub fn read_prompt(stdin: &mut dyn std::io::BufRead, limit: usize) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut prompt = Vec::new();
    stdin
        .take(MAX_PROMPT as u64 + 1)
        .read_to_end(&mut prompt)
        .map_err(|e| format!("reading the prompt: {e}"))?;
    if prompt.len() > limit {
        let bound = if prompt.len() > MAX_PROMPT {
            "at least "
        } else {
            ""
        };
        return Err(format!(
            "Agy prompt is {bound}{} bytes, over the max_prompt limit of {limit} bytes",
            prompt.len()
        ));
    }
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

pub const USAGE: &str = "usage: seat-agy run --account NAME --serves NAME --binding FILE \
--cwd DIR --model MODEL [--effort E] [--resume SESSION] [--writable DIR]... [--capture] < PROMPT";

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
    pinned: Option<&'static str>,
    version: Option<String>,
    /// The settings in force, with what `where` left in the binding.
    pub kept: Kept,
    pub binding: Binding,
    pub cwd: PathBuf,
    pub model: String,
    pub effort: Option<String>,
    pub resume: Option<String>,
    pub writable: Vec<PathBuf>,
    pub capture: bool,
}

/// Validate all arguments before probing the installed CLI's token layout.
pub async fn check(cfg: &Config, a: &Args) -> Result<Ready, String> {
    check_with_policy(cfg, a, super::command::seatbelt(), probe_version).await
}

async fn check_with_policy(
    cfg: &Config,
    a: &Args,
    seatbelt: bool,
    probe: impl AsyncFnOnce(&Config, &Path) -> Result<String, String>,
) -> Result<Ready, String> {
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
    let native = cfg.native(account).map_err(login_error)?;
    let login = match cfg.logins.checked(account) {
        Err(LoginError::Missing(_)) => cfg.checked(account),
        result => result,
    }
    .map_err(login_error)?;
    let dir = session::directory(&login, &binding).map_err(|e| e.to_string())?;
    // Held for the reads and the probe here, also before its directory is made.
    // The turn holds it anew and checks the login again.
    let _held = session::claim(&login, &binding).map_err(|e| e.to_string())?;
    // Where cap keeps the last good settings from this run, where left a copy.
    let mut cfg = cfg.clone();
    if let Ok(last) = kept::read(&dir.join(kept::FILE)) {
        cfg.kept.fall_back(last);
    }
    let cfg = &cfg;
    let pinned = if seatbelt {
        session::prepared_login(&native, &dir).map_err(|e| e.to_string())?
    } else {
        None
    };
    let mut version = None;
    if pinned.is_none() {
        if !auth::safe_login(&native) {
            return Err("unsafe native login".into());
        }
        if auth::has_candidate(&native) {
            let parent = if dir.is_dir() { &dir } else { &login };
            version = Some(probe(cfg, parent).await?);
        }
        if auth::token(&native, version.as_deref())
            .map_err(|e| e.to_string())?
            .is_none()
        {
            return Err(format!("the login of {account} is not signed in"));
        }
    }
    Ok(Ready {
        login,
        pinned,
        version,
        kept: cfg.kept.clone(),
        binding,
        cwd,
        model: model.into(),
        effort: a.effort.clone(),
        resume: a.resume.clone(),
        writable: a.writable.clone(),
        capture: a.capture,
    })
}

/// The binding of `--binding FILE`, as `where` and `forget` take it.
pub fn read_binding(file: &Path) -> Result<Binding, String> {
    let text = std::fs::File::open(file)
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

// Probe before trusting old binding contents, with an empty disposable HOME.
async fn probe_version(cfg: &Config, parent: &Path) -> Result<String, String> {
    let empty =
        tempfile::tempdir_in(parent).map_err(|e| format!("version probe directory: {e}"))?;
    let mut confined = cfg.clone();
    confined.env.retain(|(key, _)| key != "HOME");
    confined.env.push(("HOME".into(), empty.path().into()));
    super::version(&confined).await.map_err(|e| e.why)
}

fn verify_login(
    cfg: &Config,
    dir: &Path,
    version: Option<&str>,
    pinned: Option<&str>,
) -> std::io::Result<()> {
    let native = cfg.home.join(auth::NATIVE);
    if let Some(name) = pinned {
        auth::check_dirs(&native).map_err(|e| std::io::Error::other(e.to_string()))?;
        if session::prepared_login(&native, dir)? != Some(name)
            || auth::for_version(version, name == auth::UNIFIED)? != name
        {
            return Err(std::io::Error::other(
                "binding login changed, refresh with where",
            ));
        }
        return Ok(());
    }
    let name = auth::token(&native, version)?
        .ok_or_else(|| std::io::Error::other("login is not signed in"))?;
    session::link_login(&cfg.home, dir, Some(name))
}

/// Send progress as it arrives and return the success flag and final result to the kit.
pub async fn run(
    cfg: &Config,
    r: &Ready,
    prompt: &[u8],
    mut out: impl FnMut(&Value),
) -> (bool, Value) {
    let cfg = &Config {
        kept: r.kept.clone(),
        ..cfg.clone()
    };
    // A refused `--resume` is refused before the binding's directory is made.
    let (held, resume) = match &r.resume {
        Some(s) => match session::resume(&r.login, &r.binding, s, &r.model) {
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
    // Held until the capture is written: no other command may read, replace
    // or remove the directory under the turn.
    let dir = match held {
        Ok(held) => held,
        Err(e) => {
            return (
                false,
                cannot_start(&format!("the binding's directory: {e}")),
            );
        }
    };
    let input = TurnInput {
        prompt,
        model: &r.model,
        effort: r.effort.as_deref(),
        resume: resume.as_deref(),
        cwd: &r.cwd,
        writable: &r.writable,
    };
    let mut spec = command(&cfg.program, &input, &cfg.env, cfg.cargo_home.as_deref());
    // command() kept the Cargo binaries on PATH. Only the toolchain stays
    // under the original home. Cargo state and Git config follow the binding.
    if !spec.env.iter().any(|(k, _)| k == "RUSTUP_HOME") {
        spec.env
            .push(("RUSTUP_HOME".into(), cfg.home.join(".rustup").into()));
    }
    spec.env.retain(|(key, _)| key != "HOME");
    let version = match &r.version {
        Some(v) => Some(v.clone()),
        None => probe_version(cfg, &dir).await.ok(),
    };
    spec.env.push(("HOME".into(), dir.to_path_buf().into()));
    if let Err(e) = verify_login(cfg, &dir, version.as_deref(), r.pinned) {
        return (false, cannot_start(&format!("binding login: {e}")));
    }
    let src = super::usage::Sources {
        agy: &cfg.program,
        env: &spec.env,
        dir: &dir.join(super::auth::NATIVE),
        timeout: cfg.usage_timeout(),
        cleanup: cfg.cleanup(),
    };
    if let Err(e) = super::usage::probe(&src).await {
        // A code names what a retry cannot change: no login, or no CLI.
        let end = match e.code {
            Some(_) => Ended::CannotStart(e.why),
            None => Ended::SpawnFailed(e.why),
        };
        return (false, not_started(&end));
    }
    let masker = proc::launch_masker(&spec, SECRET_KEYS);
    let marker = format!("seat-agy-{}", uuid::Uuid::new_v4());

    // The tag names the session that this binding continues next. It is written before
    // `started` goes out, so that a run ended from outside (cap) after it still leaves
    // its session named for export, --resume and forget. Restore it after reaping
    // because the turn had write access to the binding throughout.

    let tag_of = |id: &str| Tag {
        name: r.binding.session_name(&r.model),
        id: id.to_string(),
        model: r.model.clone(),
        runtime_version: version.clone(),
    };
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
            saved = session::save(&r.login, &r.binding, &dir, &tag_of(id));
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

    let mut parsed = parser.finish(ran.ended.success(), &ran.stderr_tail);
    // Only the whole run says whether a limit holds: the CLI can recover from
    // an error event and from an error result.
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
        saved = session::save(&r.login, &r.binding, &dir, &tag_of(id));
    }
    if let Err(e) = saved {
        parsed.session_id = None;
        parsed.result_ok = Some(false);
        // Keep the persistence failure visible even with a full vendor error.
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
        // #2395: the capture is not among the lines; a file holds it and the result line
        // names it. The file is in the binding's directory, since the adaptor reads none
        // of the run's environment (cmd.seat.run.v1 `env`), where the turn's directory is.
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
/// the CLI said: the tree may still change (#3020).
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
    parsed.error = Some(why.chars().take(500).collect());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agy::Settings;
    use hgl_ai_kit::adaptor::login::private_dir;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    async fn fixture_check(cfg: &Config, args: &Args) -> Result<Ready, String> {
        check_with_policy(cfg, args, false, async |_, _| Ok("1.6.1".into())).await
    }

    fn config(root: &Path) -> Config {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        Config::resolve(
            &Settings {
                account: Some("agy-a".into()),
                logins: Some(root.join("logins").to_string_lossy().into_owned()),
                program: Some("/nonexistent/agy".into()),
                host: Some("h".into()),
                ..Settings::default()
            },
            &hgl_ai_kit::command::Ctx {
                env: [("HOME".into(), root.into())].into(),
                ..Default::default()
            },
        )
        .unwrap()
    }

    /// A signed-in login and a binding file of `impl-demo#12`, number 1.
    fn setup(root: &Path) -> (Config, PathBuf) {
        let cfg = config(root);
        let native = cfg.home.join(super::super::auth::NATIVE);
        private_dir(&native).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        for (name, text) in [(auth::UNIFIED, "fixture"), (auth::SIDECAR, "session")] {
            std::fs::write(native.join(name), text).unwrap();
            std::fs::set_permissions(native.join(name), std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
        let binding = root.join("binding.json");
        std::fs::write(
            &binding,
            r#"{"seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},"number":1}"#,
        )
        .unwrap();
        (cfg, binding)
    }

    fn full(root: &Path, binding: &Path) -> Vec<String> {
        args(&[
            "--account",
            "agy-a",
            "--serves",
            "impl-demo#12",
            "--binding",
            binding.to_str().unwrap(),
            "--cwd",
            root.to_str().unwrap(),
            "--model",
            "gemini-4-neon",
        ])
    }

    #[test]
    fn the_arguments_are_read_and_others_are_a_usage_error() {
        let a = Args::parse(&args(&[
            "--account=agy-a",
            "--serves",
            "impl-demo#12",
            "--writable",
            "/a",
            "--writable",
            "/b",
            "--capture",
            "--json",
        ]))
        .unwrap();
        assert_eq!(a.account.as_deref(), Some("agy-a"));
        assert_eq!(a.writable, vec![PathBuf::from("/a"), PathBuf::from("/b")]);
        assert!(a.capture);
        assert!(Args::parse(&args(&["--model"])).is_err());
        assert!(Args::parse(&args(&["--model", "m", "extra"])).is_err());
        assert!(Args::parse(&args(&["--sandbox", "x"])).is_err());
    }

    /// Item 23 of the #2416 ruling: a run without `--account`, `--serves` or its binding
    /// is refused before any process starts.
    #[tokio::test]
    async fn a_run_without_its_account_serves_or_binding_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let (cfg, binding) = setup(d.path());
        let all = full(d.path(), &binding);
        let ready = fixture_check(&cfg, &Args::parse(&all).unwrap())
            .await
            .unwrap();
        assert_eq!(ready.binding.written(), "impl-demo#12");
        for (flag, why) in [
            ("--account", "run needs --account"),
            ("--serves", "run needs --serves"),
            ("--binding", "run needs --binding"),
        ] {
            let i = all.iter().position(|a| a == flag).unwrap();
            let mut less = all.clone();
            less.drain(i..i + 2);
            let err = fixture_check(&cfg, &Args::parse(&less).unwrap())
                .await
                .unwrap_err();
            assert!(err.starts_with(why), "{flag}: {err}");
        }
        // A binding that is not one, another's serves, a control seat with a topic.
        let mut other = all.clone();
        let i = other.iter().position(|a| a == "--serves").unwrap();
        other[i + 1] = "impl-demo#13".into();
        assert!(
            fixture_check(&cfg, &Args::parse(&other).unwrap())
                .await
                .unwrap_err()
                .contains("not the binding's")
        );
        std::fs::write(
            &binding,
            r#"{"seat":{"kind":"control","name":"triage","repo":"demo","issue":12},"number":1}"#,
        )
        .unwrap();
        let err = fixture_check(&cfg, &Args::parse(&all).unwrap())
            .await
            .unwrap_err();
        assert!(err.contains("a control seat"), "{err}");
        std::fs::write(&binding, "not json").unwrap();
        assert!(
            fixture_check(&cfg, &Args::parse(&all).unwrap())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_login_that_is_missing_or_signed_out_cannot_run() {
        let d = tempfile::tempdir().unwrap();
        let (cfg, binding) = setup(d.path());
        let mut a = full(d.path(), &binding);
        let i = a.iter().position(|x| x == "agy-a").unwrap();
        a[i] = "agy-b".into();
        assert!(
            fixture_check(&cfg, &Args::parse(&a).unwrap())
                .await
                .unwrap_err()
                .contains("no login")
        );
        std::fs::remove_file(
            cfg.home
                .join(super::super::auth::NATIVE)
                .join("antigravity-oauth-token-unified"),
        )
        .unwrap();
        let err = fixture_check(&cfg, &Args::parse(&full(d.path(), &binding)).unwrap())
            .await
            .unwrap_err();
        assert!(err.contains("not signed in"), "{err}");
    }

    /// Review r26 6: a refused `--resume` leaves no binding directory, so a later
    /// `forget` has nothing to forget.
    #[tokio::test]
    async fn a_refused_resume_makes_no_binding_directory() {
        let d = tempfile::tempdir().unwrap();
        let (cfg, binding) = setup(d.path());
        let mut a = full(d.path(), &binding);
        a.extend(["--resume".to_string(), "../elsewhere".to_string()]);
        let ready = fixture_check(&cfg, &Args::parse(&a).unwrap())
            .await
            .unwrap();
        let mut lines = Vec::new();
        let (ok, result) = run(&cfg, &ready, b"go on", |v| lines.push(v.clone())).await;
        assert!(!ok);
        assert!(lines.is_empty());
        assert!(
            result["ended"]["why"]
                .as_str()
                .unwrap()
                .contains("not a session")
        );
        let dir = hgl_ai_kit::adaptor::login::binding_dir(&ready.login, &ready.binding);
        assert!(!dir.exists());
    }

    /// #2793: `where` runs with the user's HOME; Seatbelt then starts `run` with
    /// HOME replaced by an empty scratch directory. The `home` setting keeps
    /// the native login, logins root and tool paths where `where` put them.
    #[tokio::test]
    async fn a_seatbelt_scratch_home_finds_the_login_where_prepared() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let user = root.join("user");
        let scratch = root.join("seatbelt-x/home");
        private_dir(&user).unwrap();
        private_dir(&scratch).unwrap();
        let (_, file) = setup(&user);
        let at = |home: &Path, setting: Option<&Path>| {
            Config::resolve(
                &Settings {
                    account: Some("agy-a".into()),
                    home: setting.map(|p| p.to_string_lossy().into_owned()),
                    program: Some("/nonexistent/agy".into()),
                    host: Some("h".into()),
                    ..Settings::default()
                },
                &hgl_ai_kit::command::Ctx {
                    env: [
                        ("HOME".into(), home.into()),
                        ("PATH".into(), "/usr/bin".into()),
                    ]
                    .into(),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        // `where`, outside Seatbelt.
        let outside = at(&user, None);
        let binding = read_binding(&file).unwrap();
        let dir = session::prepare(&outside.checked("agy-a").unwrap(), &binding)
            .unwrap()
            .to_path_buf();
        session::link_login(&outside.home, &dir, Some(auth::UNIFIED)).unwrap();
        let args = Args::parse(&full(&user, &file)).unwrap();
        let no_probe = async |_: &Config, _: &Path| -> Result<String, String> {
            panic!("prepared login must not need a native layout probe")
        };

        // Before #2793 a confined run took the scratch HOME and could not start.
        let scratch_only = at(&scratch, None);
        assert!(
            check_with_policy(&scratch_only, &args, true, no_probe)
                .await
                .is_err()
        );
        assert!(verify_login(&scratch_only, &dir, Some("1.6.1"), Some(auth::UNIFIED)).is_err());

        let inside = at(&scratch, Some(&user));
        assert_eq!(inside.logins.root, outside.logins.root);
        let ready = check_with_policy(&inside, &args, true, no_probe)
            .await
            .unwrap();
        assert_eq!(ready.pinned, Some(auth::UNIFIED));
        assert_eq!(ready.login, outside.logins.checked("agy-a").unwrap());
        verify_login(&inside, &dir, Some("1.6.1"), ready.pinned).unwrap();
        // Cargo's executables come from the user's home, not the scratch one.
        let input = TurnInput {
            prompt: b"go on",
            model: "gemini-4-neon",
            effort: None,
            resume: None,
            cwd: &user,
            writable: &[],
        };
        let spec = command(&inside.program, &input, &inside.env, None);
        let path = spec.env.iter().rev().find(|(k, _)| k == "PATH").unwrap();
        let parts: Vec<_> = std::env::split_paths(&path.1).collect();
        assert!(parts.contains(&user.join(".cargo/bin")), "{parts:?}");
        assert!(!parts.iter().any(|p| p.starts_with(&scratch)), "{parts:?}");
    }

    #[tokio::test]
    async fn prepared_seatbelt_turn_needs_only_the_pinned_regular_file() {
        use std::fs;
        use std::os::unix::fs::symlink;
        for (name, version) in [(auth::UNIFIED, "1.6.1"), (auth::LEGACY, "1.5.29")] {
            let d = tempfile::tempdir().unwrap();
            let (cfg, file) = setup(d.path());
            let args = Args::parse(&full(d.path(), &file)).unwrap();
            let native = cfg.home.join(auth::NATIVE);
            symlink(auth::UNIFIED, native.join(auth::LEGACY)).unwrap();
            let dir = session::prepare(
                &cfg.checked("agy-a").unwrap(),
                &read_binding(&file).unwrap(),
            )
            .unwrap()
            .to_path_buf();
            session::link_login(&cfg.home, &dir, Some(name)).unwrap();

            // Make a full native scan fail. Neither the legacy name nor
            // what the session file is belongs to the single-file grant.
            fs::remove_file(native.join(auth::LEGACY)).unwrap();
            fs::create_dir(native.join(auth::LEGACY)).unwrap();
            fs::remove_file(native.join(auth::SIDECAR)).unwrap();
            fs::create_dir(native.join(auth::SIDECAR)).unwrap();
            assert!(!auth::safe_login(&native));
            let no_probe = async |_: &Config, _: &Path| -> Result<String, String> {
                panic!("prepared login must not need a native layout probe")
            };
            let ready = check_with_policy(&cfg, &args, true, no_probe)
                .await
                .unwrap();
            assert_eq!(ready.pinned, Some(name));
            verify_login(&cfg, &dir, Some(version), ready.pinned).unwrap();
            let link = dir.join(auth::NATIVE).join(auth::UNIFIED);
            fs::remove_file(&link).unwrap();
            symlink(&file, &link).unwrap();
            assert!(verify_login(&cfg, &dir, Some(version), ready.pinned).is_err());
            assert!(
                check_with_policy(&cfg, &args, true, no_probe)
                    .await
                    .is_err()
            );
        }
    }

    /// #2806: only the token is read. The sidecar can be too large or unreadable
    /// once where has linked it, but its link must still be ours. Without the
    /// file the CLI would use the plain token, which where has not linked.
    #[tokio::test]
    async fn an_unreadable_sidecar_does_not_stop_a_prepared_turn_and_a_missing_one_does() {
        use std::fs;
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let d = tempfile::tempdir().unwrap();
        let (cfg, file) = setup(d.path());
        let args = Args::parse(&full(d.path(), &file)).unwrap();
        let native = cfg.home.join(auth::NATIVE);
        let sidecar = native.join(auth::SIDECAR);
        let private = |bytes: &[u8]| {
            fs::write(&sidecar, bytes).unwrap();
            fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o600)).unwrap();
        };
        private(b"session");
        let dir = session::prepare(
            &cfg.checked("agy-a").unwrap(),
            &read_binding(&file).unwrap(),
        )
        .unwrap()
        .to_path_buf();
        session::link_login(&cfg.home, &dir, Some(auth::UNIFIED)).unwrap();
        let link = dir.join(auth::NATIVE).join(auth::SIDECAR);
        assert_eq!(link.read_link().unwrap(), sidecar);
        let no_probe = async |_: &Config, _: &Path| -> Result<String, String> {
            panic!("prepared login must not need a native layout probe")
        };
        for state in ["ungranted", "oversized"] {
            if state == "ungranted" {
                fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o000)).unwrap();
            } else {
                fs::remove_file(&sidecar).unwrap();
                private(&vec![b'x'; 256 * 1024 + 1]);
            }
            let ready = check_with_policy(&cfg, &args, true, no_probe)
                .await
                .expect(state);
            assert_eq!(ready.pinned, Some(auth::UNIFIED), "{state}");
            verify_login(&cfg, &dir, Some("1.6.1"), ready.pinned).expect(state);
        }
        // One that is gone when cap starts gets no grant, and Seatbelt then denies
        // its metadata. A closed directory does the same here, for the token too.
        for state in ["denied", "gone", "unlinked"] {
            match state {
                "denied" => {
                    fs::set_permissions(&native, fs::Permissions::from_mode(0o000)).unwrap();
                    let e = sidecar.symlink_metadata().unwrap_err();
                    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
                }
                "gone" => fs::remove_file(&sidecar).unwrap(),
                _ => fs::remove_file(&link).unwrap(),
            }
            let refused = check_with_policy(&cfg, &args, true, no_probe).await.err();
            let turn = verify_login(&cfg, &dir, Some("1.6.1"), Some(auth::UNIFIED));
            fs::set_permissions(&native, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(refused.unwrap().contains("refresh with where"), "{state}");
            assert!(turn.is_err(), "{state}");
        }
        // Where never links the unified token without it, and leaves the binding.
        let token = dir.join(auth::NATIVE).join(auth::UNIFIED);
        for linked in [true, false] {
            if !linked {
                fs::remove_file(&token).unwrap();
            }
            let e = session::link_login(&cfg.home, &dir, Some(auth::UNIFIED)).unwrap_err();
            assert!(e.to_string().contains("session file is gone"), "{e}");
            assert_eq!(token.is_symlink(), linked);
            assert!(!link.is_symlink());
        }
        // With it both are linked again. A foreign link is refused.
        private(b"session");
        session::link_login(&cfg.home, &dir, Some(auth::UNIFIED)).unwrap();
        assert!(token.is_symlink() && link.is_symlink());
        assert!(check_with_policy(&cfg, &args, true, no_probe).await.is_ok());
        fs::remove_file(&link).unwrap();
        symlink(&file, &link).unwrap();
        assert!(
            check_with_policy(&cfg, &args, true, no_probe)
                .await
                .is_err()
        );
    }

    /// The session file comes and goes between where and a turn. An unconfined
    /// turn takes the file that the CLI reads now. A prepared one keeps to what
    /// where linked: cap grants that alone, and the binding shows the CLI the same.
    #[tokio::test]
    async fn a_session_file_that_appears_after_where_changes_the_layout_with_the_links() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let (cfg, file) = setup(d.path());
        let args = Args::parse(&full(d.path(), &file)).unwrap();
        let native = cfg.home.join(auth::NATIVE);
        let put = |name: &str| {
            fs::write(native.join(name), "fixture").unwrap();
            fs::set_permissions(native.join(name), fs::Permissions::from_mode(0o600)).unwrap();
        };
        // Signed in with the plain file alone.
        fs::remove_file(native.join(auth::UNIFIED)).unwrap();
        fs::remove_file(native.join(auth::SIDECAR)).unwrap();
        put(auth::LEGACY);
        let dir = session::prepare(
            &cfg.checked("agy-a").unwrap(),
            &read_binding(&file).unwrap(),
        )
        .unwrap()
        .to_path_buf();
        let linked = |name: &str| dir.join(auth::NATIVE).join(name).is_symlink();
        verify_login(&cfg, &dir, Some("1.6.4"), None).unwrap();
        assert!(linked(auth::LEGACY) && !linked(auth::UNIFIED) && !linked(auth::SIDECAR));

        put(auth::UNIFIED);
        put(auth::SIDECAR);
        let no_probe = async |_: &Config, _: &Path| -> Result<String, String> {
            panic!("prepared login must not need a native layout probe")
        };
        let ready = check_with_policy(&cfg, &args, true, no_probe)
            .await
            .unwrap();
        assert_eq!(ready.pinned, Some(auth::LEGACY));
        verify_login(&cfg, &dir, Some("1.6.4"), ready.pinned).unwrap();
        assert!(linked(auth::LEGACY) && !linked(auth::SIDECAR));

        verify_login(&cfg, &dir, Some("1.6.4"), None).unwrap();
        assert!(!linked(auth::LEGACY) && linked(auth::UNIFIED) && linked(auth::SIDECAR));
        fs::remove_file(native.join(auth::SIDECAR)).unwrap();
        verify_login(&cfg, &dir, Some("1.6.4"), None).unwrap();
        assert!(linked(auth::LEGACY) && !linked(auth::UNIFIED) && !linked(auth::SIDECAR));
    }

    /// #2794: a turn may write a regular file over a binding link, as a token
    /// refresh does, or beside them, as a new session file. A Seatbelt turn
    /// asks for where; where and an unconfined turn unlink it and relink the
    /// native file. A directory or a foreign link there stays refused.
    #[tokio::test]
    async fn a_file_the_cli_wrote_in_the_binding_is_replaced_but_nothing_else() {
        use std::fs;
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let no_probe = async |_: &Config, _: &Path| -> Result<String, String> {
            panic!("prepared login must not need a native layout probe")
        };
        let private = |p: &Path, bytes: &str| {
            fs::write(p, bytes).unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o600)).unwrap();
        };
        for (token, version) in [(auth::UNIFIED, "1.6.1"), (auth::LEGACY, "1.5.29")] {
            for written in [auth::UNIFIED, auth::LEGACY, auth::SIDECAR] {
                let d = tempfile::tempdir().unwrap();
                let (cfg, file) = setup(d.path());
                let args = Args::parse(&full(d.path(), &file)).unwrap();
                let native = cfg.home.join(auth::NATIVE);
                private(&native.join(auth::LEGACY), "fixture");
                private(&native.join(auth::SIDECAR), "session");
                let dir = session::prepare(
                    &cfg.checked("agy-a").unwrap(),
                    &read_binding(&file).unwrap(),
                )
                .unwrap()
                .to_path_buf();
                let target = dir.join(auth::NATIVE);
                let write = || {
                    // As the CLI replaces a file: a new file renamed over the name.
                    let fresh = target.join("fresh");
                    private(&fresh, "refreshed");
                    fs::rename(&fresh, target.join(written)).unwrap();
                };
                let linked = || {
                    for name in [auth::UNIFIED, auth::LEGACY, auth::SIDECAR] {
                        let wanted =
                            name == token || (name == auth::SIDECAR && token == auth::UNIFIED);
                        let entry = target.join(name).read_link().ok();
                        assert_eq!(entry, wanted.then(|| native.join(name)), "{token} {name}");
                    }
                };
                session::link_login(&cfg.home, &dir, Some(token)).unwrap();
                write();
                let refused = check_with_policy(&cfg, &args, true, no_probe)
                    .await
                    .err()
                    .unwrap();
                assert!(refused.contains("refresh with where"), "{refused}");
                assert!(verify_login(&cfg, &dir, Some(version), Some(token)).is_err());
                // An unconfined turn relinks before it starts.
                verify_login(&cfg, &dir, Some(version), None).unwrap();
                linked();
                // As where does, then the prepared Seatbelt turn starts.
                write();
                session::link_login(&cfg.home, &dir, Some(token)).unwrap();
                linked();
                let ready = check_with_policy(&cfg, &args, true, no_probe)
                    .await
                    .unwrap();
                assert_eq!(ready.pinned, Some(token));
                verify_login(&cfg, &dir, Some(version), ready.pinned).unwrap();
                assert_eq!(fs::read(native.join(token)).unwrap(), b"fixture");

                // Neither a directory nor a foreign link is ever removed.
                let dst = target.join(written);
                for foreign in [false, true] {
                    let _ = fs::remove_file(&dst);
                    if foreign {
                        symlink(&file, &dst).unwrap();
                    } else {
                        fs::create_dir(&dst).unwrap();
                    }
                    let err = session::link_login(&cfg.home, &dir, Some(token)).unwrap_err();
                    assert_eq!(err.to_string(), "unexpected login in binding");
                    assert!(verify_login(&cfg, &dir, Some(version), None).is_err());
                    let err = session::prepared_login(&native, &dir).unwrap_err();
                    assert_eq!(err.to_string(), "unexpected login in binding");
                    let m = dst.symlink_metadata().unwrap();
                    assert!(if foreign { m.is_symlink() } else { m.is_dir() });
                    if !foreign {
                        fs::remove_dir(&dst).unwrap();
                    }
                }
                assert!(fs::read(&file).unwrap().starts_with(b"{"));
            }
        }
    }

    /// #3020: the CLI's own success does not cover a process that it left behind.
    #[test]
    fn a_run_whose_cleanup_is_unverified_is_no_success() {
        for error in [None, Some("e".repeat(500))] {
            let mut parsed = Parsed {
                result_ok: Some(true),
                error,
                ..Default::default()
            };
            assert!(parsed.success(true));
            settle(&mut parsed, true);
            assert!(parsed.success(true));
            settle(&mut parsed, false);
            assert!(!parsed.success(true));
            let error = parsed.error.unwrap();
            assert!(error.starts_with("a process of the run may still be running"));
            assert!(error.chars().count() <= 500);
        }
    }

    /// #2815: `--effort` must be one of `EFFORTS`.
    #[tokio::test]
    async fn an_invalid_effort_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let (cfg, binding) = setup(d.path());
        for good in super::super::command::EFFORTS {
            let mut a = full(d.path(), &binding);
            a.extend(["--effort".into(), good.into()]);
            let ready = fixture_check(&cfg, &Args::parse(&a).unwrap())
                .await
                .expect(good);
            assert_eq!(ready.effort.as_deref(), Some(good));
        }
        for bad in ["", "HIGH", "ultra", "--flag", "low high"] {
            let mut a = full(d.path(), &binding);
            a.extend(["--effort".into(), bad.into()]);
            let err = fixture_check(&cfg, &Args::parse(&a).unwrap())
                .await
                .unwrap_err();
            assert!(err.contains("--effort"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn the_input_limit_counts_bytes_and_includes_the_boundary() {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(root.path());
        assert_eq!(cfg.max_prompt, DEFAULT_MAX_PROMPT);
        assert_eq!(DEFAULT_MAX_PROMPT, 160 * 1024);

        let at_default = vec![b'a'; cfg.max_prompt];
        assert_eq!(
            read_prompt(&mut at_default.as_slice(), cfg.max_prompt).unwrap(),
            at_default
        );

        let mut over_default = b"secret-prompt-marker".to_vec();
        over_default.resize(cfg.max_prompt + 1, b'a');
        let err = read_prompt(&mut over_default.as_slice(), cfg.max_prompt).unwrap_err();
        assert_eq!(
            err,
            "Agy prompt is 163841 bytes, over the max_prompt limit of 163840 bytes"
        );
        assert!(!err.contains("secret-prompt-marker"));

        let mut at_utf8 = "é".as_bytes();
        assert_eq!(read_prompt(&mut at_utf8, 2).unwrap(), "é".as_bytes());
        let mut over_utf8 = "é!".as_bytes();
        let err = read_prompt(&mut over_utf8, 2).unwrap_err();
        assert_eq!(
            err,
            "Agy prompt is 3 bytes, over the max_prompt limit of 2 bytes"
        );
        assert!(!err.contains("é!"));

        let mut over_ceiling = b"secret-ceiling-marker".to_vec();
        over_ceiling.resize(MAX_PROMPT + 2, b'x');
        let err = read_prompt(&mut over_ceiling.as_slice(), cfg.max_prompt).unwrap_err();
        assert_eq!(
            err,
            format!(
                "Agy prompt is at least {} bytes, over the max_prompt limit of {} bytes",
                MAX_PROMPT + 1,
                cfg.max_prompt
            )
        );
        assert!(!err.contains("secret-ceiling-marker"));
    }
}
