//! `run` (cmd.seat.run.v1): one headless Claude Code run under an account's login, in a
//! binding's own directory. The parts are v2's (`run_agent`: the command, the process,
//! the parser and the capture, `crates/seats/src/adapter.rs`); written new: the
//! arguments, the login and binding, and the lines out.
//!
//! Every call that gets past its usage writes exactly one result line, last; one that
//! lacks what it needs (item 23 of the #2416 ruling: `--account`, `--serves` or the
//! binding) is refused as `cannot-start`, exit 1, before any process starts.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, getpgid, kill_process_group, waitid};
use serde_json::{Map, Value, json};

use super::command::{TurnInput, command};
use super::parser::Parser;
use super::session::{self, Tag};
use super::{Config, SECRET_KEYS, UNATTENDED, auth, renewal};
use hgl_ai_kit::adaptor::binding::{Binding, account_ok, model_ok};
use hgl_ai_kit::adaptor::capture::{Capture, Captured};
use hgl_ai_kit::adaptor::login::{LoginError, binding_dir};
use hgl_ai_kit::adaptor::proc::{self, Ended, Run, TreeId};
use hgl_ai_kit::adaptor::turn::{Parsed, ended};

/// The longest prompt read from stdin.
pub const MAX_PROMPT: usize = 16 << 20;

/// How long a stopped run may take to end and be cleaned up: longer than the kit's own
/// waits for that together.
const STOPPED: Duration = Duration::from_secs(30);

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

pub const USAGE: &str = "usage: seat-claude run --account NAME --serves NAME --binding FILE \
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
    pub binding: Binding,
    pub cwd: PathBuf,
    pub model: String,
    pub effort: Option<String>,
    pub resume: Option<String>,
    pub writable: Vec<PathBuf>,
    pub capture: bool,
}

/// The checks before any process starts; `Err` is why the run cannot start.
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
    let cwd = a.cwd.as_deref().ok_or("run needs --cwd")?;
    let cwd = cwd
        .canonicalize()
        .ok()
        .filter(|d| d.is_dir())
        .ok_or_else(|| format!("--cwd {}: no such directory", cwd.display()))?;
    let login = match cfg.logins.checked(account) {
        Ok(d) => d,
        Err(LoginError::Missing(_)) => return Err(format!("no login for the account {account}")),
        Err(e) => return Err(format!("the login of {account}: {e}")),
    };
    let file = std::fs::metadata(login.join(auth::FILE)).map(drop);
    if !signed_in(file, &login, &binding_dir(&login, &binding)) {
        return Err(format!("the login of {account} is not signed in"));
    }
    Ok(Ready {
        login,
        binding,
        cwd,
        model: model.into(),
        effort: a.effort.clone(),
        resume: a.resume.clone(),
        writable: a.writable.clone(),
        capture: a.capture,
    })
}

/// Whether a run in the binding's directory `dir` has a sign-in, where `file` is what the
/// system says of the login's. In a run's sandbox only the binding's own copy can be read,
/// and on macOS the login's cannot even be seen: `where` gave the copy before the run.
fn signed_in(file: std::io::Result<()>, login: &Path, dir: &Path) -> bool {
    match file {
        Ok(()) => auth::present(login) || auth::present(dir),
        Err(e) => e.kind() == std::io::ErrorKind::PermissionDenied && auth::present(dir),
    }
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
    let mut m = Map::new();
    m.insert("line".into(), "result".into());
    m.insert("result_ok".into(), Value::Null);
    m.insert("ended".into(), ended(&Ended::CannotStart(why.into())));
    Value::Object(m)
}

/// Send progress as it arrives and return the success flag and final result to the kit.
/// A sign-in that the CLI renews reaches the login here, or from a sandbox by the next
/// `where`, `usage` or `forget` of the login ([`renewal`]).
pub async fn run(cfg: &Config, r: &Ready, prompt: &[u8], out: impl FnMut(&Value)) -> (bool, Value) {
    share(cfg, r).await;
    let ended = turn(cfg, r, prompt, out).await;
    share(cfg, r).await;
    ended
}

/// Failing here costs the run nothing: it has its binding's copy.
async fn share(cfg: &Config, r: &Ready) {
    match renewal::settle(cfg, &r.login, renewal::now()).await {
        Err(e) if e.kind() != std::io::ErrorKind::PermissionDenied => {
            tracing::warn!("the login's sign-in: {e}");
        }
        _ => {}
    }
}

async fn turn(
    cfg: &Config,
    r: &Ready,
    prompt: &[u8],
    mut out: impl FnMut(&Value),
) -> (bool, Value) {
    // A refused `--resume` is refused before the binding's directory is made.
    let dir = binding_dir(&r.login, &r.binding);
    let resume = match &r.resume {
        Some(s) => match session::resume(&r.login, &r.binding, &dir, s, &r.cwd) {
            Ok(id) => Some(id),
            Err(refusal) => {
                return (
                    false,
                    cannot_start(&format!("--resume {s}: {}", refusal.error)),
                );
            }
        },
        None => None,
    };
    if let Err(e) = session::prepare(&r.login, &r.binding) {
        return (
            false,
            cannot_start(&format!("the binding's directory: {e}")),
        );
    }
    let input = TurnInput {
        prompt,
        model: &r.model,
        effort: r.effort.as_deref(),
        resume: resume.as_deref(),
        cwd: &r.cwd,
        writable: &r.writable,
    };
    let mut spec = command(&cfg.program, &input, &cfg.env);
    spec.env.push((super::VARIABLE.into(), dir.clone().into()));
    if let Err(e) = super::keychain::keep_out(&mut spec) {
        return (false, cannot_start(&e.to_string()));
    }
    let masker = proc::launch_masker(&spec, SECRET_KEYS);
    let marker = format!("seat-claude-{}", uuid::Uuid::new_v4());

    // The tag names the session that this binding continues next. It is written before
    // `started` goes out, so that a run ended from outside (cap) after it still leaves
    // its session named for export, --resume and forget; again at the end if it changed.
    let mut tags = TagState::new(&dir, &r.binding, &r.model);

    let mut parser = Parser::new();
    let mut capture = Capture::new(r.capture);
    let mut started = false;
    let mut lines = 0_usize;
    let mut usage = false;
    let mut limit: Option<Map<String, Value>> = None;
    let stop = tokio::sync::Notify::new();
    let on_line = |line: &str| {
        lines += 1;
        parser.line(line);
        super::capture::line(&mut capture, line);
        // What the CLI wrote before it was stopped still counts.
        if parser.denied_tool.is_some() {
            stop.notify_one();
        } else if !started
            && parser.init
            && let Some(id) = parser.session_id()
        {
            started = true;
            if tags.record(id, parser.version.as_ref()) {
                out(&json!({"line": "started", "session_id": id}));
            }
        }
        let now = parser.limit();
        if now.is_some() && now != limit {
            out(&Value::Object(now.clone().unwrap_or_default()));
            limit = now;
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
    };
    let mut running = Box::pin(proc::run(
        &spec, UNATTENDED, &masker, cfg.limits, &marker, on_line,
    ));
    let ran = tokio::select! {
        biased;
        ran = &mut running => Some(ran),
        () = stop.notified() => None,
    };
    let ran = match ran {
        Some(ran) => {
            drop(running);
            ran
        }
        None => stopped(running, &marker, cfg.limits.kill_grace).await,
    };
    let denied = parser
        .denied_tool
        .map(|tool| format!("the CLI started with the tool {tool}, which no run may have"));
    // Roles takes `cannot-start` as proof that nothing was written (hgl-ai#3730): only
    // where the CLI said nothing else, before or after, also of a hook or in a line that
    // was too long, and none of it is left. Off Linux that is not checked in full.
    if let Some(why) = &denied
        && cfg!(target_os = "linux")
        && lines == 1
        && ran.long_lines == 0
        && ran.reaped
    {
        return (false, cannot_start(why));
    }

    let version = parser.version.clone();
    let mut parsed = parser.finish(ran.ended.success(), &ran.stderr_tail);
    if let Some(id) = &parsed.session_id {
        tags.record(id, version.as_ref());
    }
    tags.settle(&mut parsed);
    if let Some(why) = &denied {
        fail(&mut parsed, why);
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
        match write_capture(&dir, &capture.finish()) {
            Ok(file) => {
                result.insert("capture".into(), file.to_string_lossy().into_owned().into());
            }
            Err(e) => tracing::warn!("writing the capture: {e}"),
        }
    }
    (success, Value::Object(result))
}

/// End the run now: the CLI's process group is killed, and on Linux whatever has the run's
/// marker. The kit then reads what the CLI had written, and its own cleanup of a run that
/// ended checks the rest. Where the group is not found, dropping the run kills it: nobody
/// checks that, and lines not yet read are lost.
async fn stopped(running: impl Future<Output = Run>, marker: &str, grace: Duration) -> Run {
    // The marker alone does not do: the CLI's environment may not be readable.
    let killed = kill_child();
    if let Err(e) = &killed {
        tracing::warn!("the stopped run's process group: {e}");
    }
    if killed.is_ok() {
        let tree = TreeId {
            marker: Some(marker.into()),
            pgid: None,
        };
        let both = async { tokio::join!(running, proc::reap(&tree, Duration::ZERO, grace)).0 };
        if let Ok(ran) = tokio::time::timeout(STOPPED, both).await {
            return ran;
        }
    }
    Run {
        ended: Ended::Exited(128 + libc::SIGKILL),
        stderr_tail: String::new(),
        long_lines: 0,
        reaped: false,
    }
}

/// Kill the process group of this process's live child, the run's CLI: no other child is
/// alive during a run. The kernel answers for a child by its id, whatever else of it can be
/// read. `Ok`: it is killed, or known to have ended. Any doubt is an error.
///
/// The signal follows the look at once, since the kit collects the CLI when it ends. Its own
/// cleanup signals the group by the same id, after that.
fn kill_child() -> std::io::Result<()> {
    let mut ended = false;
    for pid in candidates()?.into_iter().filter_map(Pid::from_raw) {
        match child_ended(WaitId::Pid(pid)) {
            Ok(false) => {}
            Ok(true) => {
                ended = true;
                continue;
            }
            Err(Errno::CHILD) => continue,
            Err(e) => return Err(e.into()),
        }
        let killed = match getpgid(Some(pid)) {
            Ok(group) if group == pid => kill_process_group(group, Signal::KILL),
            Ok(_) => return Err(std::io::Error::other("the CLI leads no process group")),
            Err(e) => Err(e),
        };
        return match killed {
            // It can have ended in between.
            Err(e) if !matches!(child_ended(WaitId::Pid(pid)), Ok(true) | Err(Errno::CHILD)) => {
                Err(e.into())
            }
            _ => Ok(()),
        };
    }
    match child_ended(WaitId::All) {
        // Collected already.
        Err(Errno::CHILD) => Ok(()),
        Ok(_) if ended => Ok(()),
        Ok(_) => Err(std::io::Error::other("the CLI was not found")),
        Err(e) => Err(e.into()),
    }
}

/// Whether the child has ended. It is left to be collected by the kit. `Errno::CHILD`: there
/// is no such child.
fn child_ended(id: WaitId<'_>) -> rustix::io::Result<bool> {
    let look = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
    waitid(id, look).map(|ended| ended.is_some())
}

/// The ids that a child can have: on Linux those in `/proc`, elsewhere every one, since a
/// sandbox can refuse the list (macOS: up to 99999).
fn candidates() -> std::io::Result<Vec<i32>> {
    if !cfg!(target_os = "linux") {
        return Ok((2..100_000).collect());
    }
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        pids.extend(
            entry?
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i32>().ok()),
        );
    }
    Ok(pids)
}

/// A run whose processes could not be verified to have ended is no success, whatever
/// the CLI said: the tree may still change (#3020).
fn settle(parsed: &mut Parsed, reaped: bool) {
    if !reaped {
        fail(parsed, "a process of the run may still be running");
    }
}

/// The run is no success, for `why`, which goes before the error it has.
fn fail(parsed: &mut Parsed, why: &str) {
    let mut why = String::from(why);
    if let Some(error) = parsed.error.take() {
        why.push_str(". ");
        why.push_str(&error);
    }
    parsed.result_ok = Some(false);
    parsed.error = Some(why.chars().take(500).collect());
}

struct TagState<'a> {
    dir: &'a Path,
    name: String,
    model: &'a str,
    earlier: Option<String>,
    written: Option<Tag>,
    error: Option<std::io::Error>,
}

impl<'a> TagState<'a> {
    fn new(dir: &'a Path, binding: &Binding, model: &'a str) -> Self {
        let earlier = session::read_tag(dir).and_then(|t| t.runtime_version);
        Self {
            dir,
            name: binding.session_name(model),
            model,
            earlier,
            written: None,
            error: None,
        }
    }

    fn record(&mut self, id: &str, version: Option<&String>) -> bool {
        let tag = Tag {
            name: self.name.clone(),
            id: id.to_string(),
            model: self.model.to_string(),
            runtime_version: version.cloned().or_else(|| self.earlier.clone()),
        };
        if self.written.as_ref() == Some(&tag) {
            return true;
        }
        match session::write_tag(self.dir, &tag) {
            Ok(()) => {
                self.written = Some(tag);
                self.error = None;
                true
            }
            Err(e) => {
                tracing::warn!("writing the session's tag: {e}");
                self.error = Some(e);
                false
            }
        }
    }

    fn settle(self, parsed: &mut Parsed) {
        if let Some(e) = self.error {
            // The CLI ran. Preserve its exit status but give roles no session proof.
            parsed.session_id = None;
            fail(parsed, &format!("writing the session's tag: {e}"));
        }
    }
}

/// The capture of one run, as v2's `Captured`: `<binding dir>/captures/<uuid>.json`.
fn write_capture(dir: &Path, c: &Captured) -> std::io::Result<PathBuf> {
    use std::io::Write as _;

    use rustix::fs::{AtFlags, CWD, Mode, OFlags, mkdirat, openat, unlinkat};

    let bytes = serde_json::to_vec(c)?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let root = openat(CWD, dir, dir_flags, Mode::empty())?;
    match mkdirat(&root, "captures", Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    // The CLI could have replaced captures during the run. Pin it without following a link.
    let parent = openat(&root, "captures", dir_flags, Mode::empty())?;
    let name = format!("{}.json", uuid::Uuid::new_v4());
    let fd = openat(
        &parent,
        name.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )?;
    let mut file = std::fs::File::from(fd);
    if let Err(e) = file.write_all(&bytes) {
        let _ = unlinkat(&parent, name.as_str(), AtFlags::empty());
        return Err(e);
    }
    Ok(dir.join("captures").join(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::Settings;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn config(root: &Path) -> Config {
        Config::resolve(
            &Settings {
                logins: Some(root.join("logins").to_string_lossy().into_owned()),
                program: Some("/nonexistent/claude".into()),
                host: Some("h".into()),
                ..Settings::default()
            },
            &Default::default(),
        )
        .unwrap()
    }

    /// A signed-in login and a binding file of `impl-demo#12`, number 1.
    fn setup(root: &Path) -> (Config, PathBuf) {
        let cfg = config(root);
        let login = cfg.logins.create("claude-a").unwrap();
        std::fs::write(
            login.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"a-token-for-tests"}}"#,
        )
        .unwrap();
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
            "claude-a",
            "--serves",
            "impl-demo#12",
            "--binding",
            binding.to_str().unwrap(),
            "--cwd",
            root.to_str().unwrap(),
            "--model",
            "claude-opus-5-5",
        ])
    }

    #[test]
    fn the_arguments_are_read_and_others_are_a_usage_error() {
        let a = Args::parse(&args(&[
            "--account=claude-a",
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
        assert_eq!(a.account.as_deref(), Some("claude-a"));
        assert_eq!(a.writable, vec![PathBuf::from("/a"), PathBuf::from("/b")]);
        assert!(a.capture);
        assert!(Args::parse(&args(&["--model"])).is_err());
        assert!(Args::parse(&args(&["--model", "m", "extra"])).is_err());
        assert!(Args::parse(&args(&["--sandbox", "x"])).is_err());
    }

    /// Item 23 of the #2416 ruling: a run without `--account`, `--serves` or its binding
    /// is refused before any process starts.
    #[test]
    fn a_run_without_its_account_serves_or_binding_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let (cfg, binding) = setup(d.path());
        let all = full(d.path(), &binding);
        let ready = check(&cfg, &Args::parse(&all).unwrap()).unwrap();
        assert_eq!(ready.binding.written(), "impl-demo#12");
        for (flag, why) in [
            ("--account", "run needs --account"),
            ("--serves", "run needs --serves"),
            ("--binding", "run needs --binding"),
        ] {
            let i = all.iter().position(|a| a == flag).unwrap();
            let mut less = all.clone();
            less.drain(i..i + 2);
            let err = check(&cfg, &Args::parse(&less).unwrap()).unwrap_err();
            assert!(err.starts_with(why), "{flag}: {err}");
        }
        // A binding that is not one, another's serves, a control seat with a topic.
        let mut other = all.clone();
        let i = other.iter().position(|a| a == "--serves").unwrap();
        other[i + 1] = "impl-demo#13".into();
        assert!(
            check(&cfg, &Args::parse(&other).unwrap())
                .unwrap_err()
                .contains("not the binding's")
        );
        std::fs::write(
            &binding,
            r#"{"seat":{"kind":"control","name":"triage","repo":"demo","issue":12},"number":1}"#,
        )
        .unwrap();
        let err = check(&cfg, &Args::parse(&all).unwrap()).unwrap_err();
        assert!(err.contains("a control seat"), "{err}");
        std::fs::write(&binding, "not json").unwrap();
        assert!(check(&cfg, &Args::parse(&all).unwrap()).is_err());
    }

    #[test]
    fn a_login_that_is_missing_or_signed_out_cannot_run() {
        let d = tempfile::tempdir().unwrap();
        let (cfg, binding) = setup(d.path());
        let mut a = full(d.path(), &binding);
        let i = a.iter().position(|x| x == "claude-a").unwrap();
        a[i] = "claude-b".into();
        assert!(
            check(&cfg, &Args::parse(&a).unwrap())
                .unwrap_err()
                .contains("no login")
        );
        std::fs::remove_file(cfg.logins.dir("claude-a").join(".credentials.json")).unwrap();
        let err = check(&cfg, &Args::parse(&full(d.path(), &binding)).unwrap()).unwrap_err();
        assert!(err.contains("not signed in"), "{err}");
    }

    /// cap on macOS hides the login's file from a run, which is no sign-out (hgl-ai#5426).
    #[test]
    fn a_login_that_cannot_be_seen_runs_on_the_bindings_copy() {
        use std::io::{Error, ErrorKind};
        let d = tempfile::tempdir().unwrap();
        let (login, dir) = (d.path().join("login"), d.path().join("binding"));
        std::fs::create_dir(&dir).unwrap();
        let hidden = || Err(Error::from(ErrorKind::PermissionDenied));
        assert!(!signed_in(hidden(), &login, &dir));
        let text = r#"{"claudeAiOauth":{"accessToken":"a-token-for-tests"}}"#;
        std::fs::write(dir.join(auth::FILE), text).unwrap();
        assert!(signed_in(hidden(), &login, &dir));
        assert!(signed_in(Ok(()), &login, &dir));
        // Signed out by hand: the copy does not count.
        assert!(!signed_in(Err(ErrorKind::NotFound.into()), &login, &dir));
    }

    /// A refusal is a result line of its own, the contract's `cannot-start`.
    #[tokio::test]
    async fn a_run_that_cannot_start_writes_its_result() {
        let d = tempfile::tempdir().unwrap();
        let (cfg, binding) = setup(d.path());
        let ready = check(&cfg, &Args::parse(&full(d.path(), &binding)).unwrap()).unwrap();
        let mut lines = Vec::new();
        let (ok, result) = run(&cfg, &ready, b"hello", |v| lines.push(v.clone())).await;
        assert!(!ok);
        assert!(lines.is_empty());
        assert_eq!(result["line"], "result");
        assert_eq!(result["result_ok"], Value::Null);
        assert_eq!(result["ended"]["kind"], "cannot-start");
        assert_eq!(
            cannot_start("no such program"),
            json!({"line": "result", "result_ok": null,
                   "ended": {"kind": "cannot-start", "why": "no such program"}})
        );
    }

    /// Review r26 6: a refused `--resume` leaves no binding directory, so a later
    /// `forget` has nothing to forget.
    #[tokio::test]
    async fn a_refused_resume_makes_no_binding_directory() {
        let d = tempfile::tempdir().unwrap();
        let (cfg, binding) = setup(d.path());
        let mut a = full(d.path(), &binding);
        a.extend(["--resume".to_string(), "../elsewhere".to_string()]);
        let ready = check(&cfg, &Args::parse(&a).unwrap()).unwrap();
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
        let dir = binding_dir(&ready.login, &ready.binding);
        assert!(!dir.exists());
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

    #[test]
    fn write_capture_creates_private_files_and_refuses_symlinks() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let d = tempfile::tempdir().unwrap();
        let captured = Captured {
            summary: Some("done".into()),
            ..Captured::default()
        };
        let file = write_capture(d.path(), &captured).unwrap();
        assert_eq!(file.parent().unwrap(), d.path().join("captures"));
        let meta = std::fs::symlink_metadata(&file).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let dir_meta = std::fs::symlink_metadata(d.path().join("captures")).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
        let expected = serde_json::to_vec(&captured).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), expected);

        let outside = tempfile::tempdir().unwrap();
        let binding_with_link = tempfile::tempdir().unwrap();
        symlink(outside.path(), binding_with_link.path().join("captures")).unwrap();
        assert!(write_capture(binding_with_link.path(), &captured).is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);

        let dir_link = d.path().join("binding-link");
        symlink(outside.path(), &dir_link).unwrap();
        assert!(write_capture(&dir_link, &captured).is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn failed_tag_write_retries_and_fails_run_instead_of_pointing_to_old_session() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let b = Binding::from_value(&json!({
            "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12},
            "number": 1,
        }))
        .unwrap();
        let old = Tag {
            name: b.session_name("claude-opus-5-5"),
            id: "old-id".into(),
            model: "claude-opus-5-5".into(),
            runtime_version: Some("2.1.0".into()),
        };
        session::write_tag(dir, &old).unwrap();

        let huge = "v".repeat(session::MAX_TAG as usize);
        let mut tags = TagState::new(dir, &b, "claude-opus-5-5");
        assert!(!tags.record("new-id", Some(&huge)));
        assert!(tags.written.is_none());
        assert_eq!(session::read_tag(dir), Some(old.clone()));
        // A second attempt still runs because the failed write was not recorded as complete.
        assert!(!tags.record("new-id", Some(&huge)));
        let mut parsed = Parsed {
            session_id: Some("new-id".into()),
            result_ok: Some(true),
            ..Default::default()
        };
        tags.settle(&mut parsed);
        assert!(!parsed.success(true));
        assert_eq!(parsed.session_id, None);
        let error = parsed.error.as_deref().unwrap();
        assert!(error.starts_with("writing the session's tag:"));
        assert_eq!(session::read_tag(dir), Some(old));

        // If a retry succeeds with a bounded version, the new session is kept.
        let mut recovered = TagState::new(dir, &b, "claude-opus-5-5");
        assert!(!recovered.record("new-id", Some(&huge)));
        assert!(recovered.record("new-id", Some(&"2.1.1".to_string())));
        let mut ok = Parsed {
            session_id: Some("new-id".into()),
            result_ok: Some(true),
            ..Default::default()
        };
        recovered.settle(&mut ok);
        assert!(ok.success(true));
        assert_eq!(ok.session_id.as_deref(), Some("new-id"));
        assert_eq!(session::read_tag(dir).unwrap().id, "new-id");
    }
}
