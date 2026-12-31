//! `run` (cmd.seat.run.v1): one headless Codex run under an account's login, in a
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
use super::parser::Parser;
use super::session::{self, Tag};
use super::{Config, SECRET_KEYS, UNATTENDED};
use hgl_ai_kit::adaptor::binding::{Binding, account_ok, model_ok};
use hgl_ai_kit::adaptor::capture::{Capture, Captured};
use hgl_ai_kit::adaptor::login::{LoginError, binding_dir, private_dir};
use hgl_ai_kit::adaptor::proc::{self, Ended};
use hgl_ai_kit::adaptor::turn::{Parsed, ended};

/// The adaptor's allocation bound, independent of the CLI's input limit.
pub const MAX_PROMPT: usize = 16 << 20;
/// Codex counts Unicode scalar values in MAX_USER_INPUT_TEXT_CHARS.
pub const DEFAULT_PROMPT_CHARS: usize = 1 << 20;

pub fn read_prompt(
    stdin: &mut dyn std::io::BufRead,
    limit: usize,
    char_limit: usize,
) -> Result<Vec<u8>, String> {
    use std::io::Read;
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
            "Codex prompt is {bound}{} bytes, over the max_prompt limit of {limit} bytes",
            prompt.len()
        ));
    }
    let text = std::str::from_utf8(&prompt).map_err(|_| "Codex needs a UTF-8 prompt")?;
    let count = text.chars().count();
    if count > char_limit {
        return Err(format!(
            "Codex prompt is {count} characters, over the max_prompt_chars limit of {char_limit} characters"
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
    /// The contract's; nothing here grants it. cap's own `--writable` does.
    pub writable: Vec<PathBuf>,
    pub capture: bool,
}

/// The arguments are not a run's: a result that cannot start (cmd.seat.run.v1 has no
/// exit 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage(pub String);

pub const USAGE: &str = "usage: seat-codex run --account NAME --serves NAME --binding FILE \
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
    let dir = binding_dir(&login, &binding);
    let confined = super::auth::login_dir_confined(&login);
    if !signed_in_with(super::auth::present(&login), confined, &dir)
        .map_err(|e| format!("reading auth.json: {e}"))?
    {
        return Err(format!("the login of {account} is not signed in"));
    }
    Ok(Ready {
        login,
        binding,
        cwd,
        model: model.into(),
        effort: a.effort.clone(),
        resume: a.resume.clone(),
        capture: a.capture,
    })
}

/// Whether a run in the binding's directory `dir` has a sign-in. Outside OS confinement,
/// `<login>/auth.json` is authoritative and ordinary permission errors fail closed. Inside
/// `cap`'s sandbox (`confined == true`), `<login>/auth.json` is denied (`PermissionDenied`),
/// so the binding's own private copy placed by `where` counts instead.
fn signed_in_with(
    login: std::io::Result<bool>,
    confined: bool,
    dir: &Path,
) -> std::io::Result<bool> {
    match login {
        Ok(present) => Ok(present),
        Err(e) if confined && e.kind() == std::io::ErrorKind::PermissionDenied => {
            super::auth::present(dir)
        }
        Err(e) => Err(e),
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
pub async fn run(
    cfg: &Config,
    r: &Ready,
    prompt: &[u8],
    mut out: impl FnMut(&Value),
) -> (bool, Value) {
    // A refused `--resume` is refused before the binding's directory is made.
    let dir = binding_dir(&r.login, &r.binding);
    let resume = match &r.resume {
        Some(s) => match session::resume(&r.login, &r.binding, &dir, s, &r.model) {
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
    if let Err(e) = session::prepare_for_run(&r.login, &r.binding) {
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
        capture: r.capture,
    };
    let mut spec = command(&cfg.program, &input, &cfg.env);
    spec.env.push((super::VARIABLE.into(), dir.clone().into()));
    let mut masker = proc::launch_masker(&spec, SECRET_KEYS);
    mask_login(&mut masker, &dir);
    let marker = format!("seat-codex-{}", uuid::Uuid::new_v4());

    // The tag names the session that this binding continues next. It is written before
    // `started` goes out, so that a run ended from outside (cap) after it still leaves
    // its session named for export, --resume and forget. Update it if the id changes.
    let tag_of = |id: &str| Tag {
        name: r.binding.session_name(&r.model),
        id: id.to_string(),
        model: r.model.clone(),
        runtime_version: None,
    };
    let mut written = None;
    let mut tag_error = None;

    let mut parser = Parser::new();
    let mut capture = Capture::new(r.capture);
    let mut usage = false;
    let mut limit: Option<Map<String, Value>> = None;
    let ran = proc::run(&spec, UNATTENDED, &masker, cfg.limits, &marker, |line| {
        parser.line(line);
        super::capture::line(&mut capture, line);
        if tag_error.is_none()
            && let Some(id) = parser.session_id()
            && written.as_deref() != Some(id)
        {
            match session::write_tag(&dir, &tag_of(id)) {
                Ok(()) => {
                    if written.is_none() {
                        out(&json!({"line": "started", "session_id": id}));
                    }
                    written = Some(id.to_owned());
                }
                Err(e) => tag_error = Some(e),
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
    })
    .await;

    let answered = parser.answered();
    let refusal = parser.refusal_reason();
    let limit = cfg.max_prompt_chars;
    // Keep the launch values even if auth.json has since changed or disappeared.
    mask_login(&mut masker, &dir);
    let terminal = if !answered && !ran.ended.success() {
        startup_error(
            &masker.line(&ran.stderr_tail),
            &String::from_utf8_lossy(prompt),
            limit,
        )
    } else {
        None
    };
    // Retry classification sees the full masked tail, including failures
    // after an answer. Only the recognized diagnostic can reach the result.
    let mut parsed = parser.finish(ran.ended.success(), &ran.stderr_tail);
    if parsed.success(ran.ended.success()) {
        // A warning that the CLI recovered from is not a terminal error.
        parsed.error = None;
    } else {
        let message = masker.line(parsed.error.as_deref().unwrap_or_default());
        let structured = structured_error(&parsed, refusal, &message, limit);
        parsed.error = if parsed.result_ok.is_none() {
            terminal.or(structured)
        } else {
            structured.or(terminal)
        };
        if !answered && parsed.error.is_none() {
            parsed.error = Some("Codex stopped before its first answer".into());
        }
    }
    if let Some(e) = tag_error {
        // The CLI ran. Preserve its exit status but give roles no session proof.
        parsed.session_id = None;
        parsed.result_ok = Some(false);
        parsed.error = Some(format!("writing the session's tag: {e}"));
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

fn mask_login(masker: &mut proc::Masker, dir: &Path) {
    let Ok(Some(bytes)) = super::auth::credentials(dir) else {
        return;
    };
    let Ok(login) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    for value in [
        &login["OPENAI_API_KEY"],
        &login["tokens"]["access_token"],
        &login["tokens"]["refresh_token"],
        &login["tokens"]["id_token"],
        &login["tokens"]["account_id"],
    ] {
        if let Some(secret) = value.as_str() {
            masker.add(secret.as_bytes());
        }
    }
}

/// A terminal error starts with a CLI header. Only the immediately following
/// causes belong to it. An unrelated log line ends the block, even at EOF.
fn startup_error(stderr: &str, prompt: &str, limit: usize) -> Option<String> {
    let mut lines = stderr.lines().map(str::trim).peekable();
    let mut terminal = None;
    while let Some(line) = lines.next() {
        let header = line
            .strip_prefix("Error: ")
            .or_else(|| line.strip_prefix("ERROR: "))
            .or_else(|| line.strip_prefix("error: "));
        let bare = line == "failed to start turn" && lines.peek() == Some(&"Caused by:");
        if header.is_none() && !bare {
            continue;
        }
        // A prompt can itself contain a complete error block.
        if prompt.lines().any(|input| input.trim() == line) {
            continue;
        }
        let mut error = if bare {
            String::from("failed to start turn")
        } else {
            let Some(reason) = header.and_then(|s| runtime_reason(s, limit)) else {
                continue;
            };
            format!("Error: {reason}")
        };
        if lines.peek() == Some(&"Caused by:") {
            lines.next();
        }
        for _ in 0..2 {
            let Some(cause) = lines.peek().and_then(|line| network_cause(line)) else {
                break;
            };
            lines.next();
            error.push('\n');
            error.push_str(cause);
        }
        terminal = Some(error);
    }
    terminal
}

/// Reconstruct only fixed wording and the independently configured limit.
/// Never return a substring of stderr or a free-form provider message.
fn runtime_reason(message: &str, limit: usize) -> Option<String> {
    let message = message.strip_prefix("turn/start: ").unwrap_or(message);
    let (start, reason) = match message.strip_prefix("turn/start failed: ") {
        Some(reason) => ("turn/start failed: ", reason),
        None => ("", message),
    };
    let maximum = format!("Input exceeds the maximum length of {limit} characters.");
    if reason == maximum {
        return Some(format!("{start}{maximum}"));
    }
    let fixed = match reason {
        "input rejected" => "input rejected",
        "failed to start turn" => "failed to start turn",
        "permission denied" => "permission denied",
        "model unavailable" => "model unavailable",
        "stream disconnected" => "stream disconnected",
        "stream disconnected before completion" => "stream disconnected before completion",
        "Invalid request." => "Invalid request.",
        "Request declined." => "Request declined.",
        "Request blocked by policy." => "Request blocked by policy.",
        "Request blocked by policy. This does not count toward your usage limit." => {
            "Request blocked by policy. This does not count toward your usage limit."
        }
        "Request blocked by policy, not by a rate limit." => {
            "Request blocked by policy, not by a rate limit."
        }
        _ => network_cause(reason)?,
    };
    Some(format!("{start}{fixed}"))
}

fn network_cause(line: &str) -> Option<&'static str> {
    match line {
        "network error" => Some("network error"),
        "connection refused" => Some("connection refused"),
        "connection timed out" => Some("connection timed out"),
        "connection reset by peer" => Some("connection reset by peer"),
        "temporary failure in name resolution" => Some("temporary failure in name resolution"),
        "name or service not known" => Some("name or service not known"),
        _ if line.starts_with("could not resolve host: ") => Some("could not resolve host"),
        _ => None,
    }
}

fn structured_error(
    parsed: &Parsed,
    refusal: Option<&str>,
    message: &str,
    limit: usize,
) -> Option<String> {
    if parsed.refused
        && let Some(reason) = refusal
    {
        return Some(reason.into());
    }
    // The message can echo a prompt. Its numbers cannot establish a retry time.
    if parsed.rate_limit {
        return Some("Rate limit reached.".into());
    }
    if parsed.quota {
        return Some("You've hit your usage limit.".into());
    }
    if message.starts_with("stream disconnected before completion: error decoding response body") {
        return Some("stream disconnected before completion: error decoding response body".into());
    }
    runtime_reason(message, limit).or_else(|| parsed.network.then(|| "network error".into()))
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

/// The capture of one run, as v2's `Captured`: `<binding dir>/captures/<uuid>.json`.
fn write_capture(dir: &Path, c: &Captured) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::fs::OpenOptionsExt as _;

    let captures = dir.join("captures");
    private_dir(&captures)?;
    // The CLI could have replaced captures since prepare(). Pin it before creating a file.
    let parent = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&captures)?;
    let name = format!("{}.json", uuid::Uuid::new_v4());
    let leaf = std::ffi::CString::new(name.as_str()).expect("UUID filename");
    // SAFETY: parent and the single NUL-terminated component live through openat.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            leaf.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor owned by this call.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(&serde_json::to_vec(c)?)?;
    Ok(captures.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::Settings;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn config(root: &Path) -> Config {
        Config::resolve(
            &Settings {
                logins: Some(root.join("logins").to_string_lossy().into_owned()),
                program: Some("/nonexistent/codex".into()),
                host: Some("h".into()),
                ..Settings::default()
            },
            &Default::default(),
        )
        .unwrap()
    }

    #[test]
    fn the_input_limit_counts_bytes_and_includes_the_boundary() {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(root.path());
        assert_eq!(cfg.max_prompt_chars, 1_048_576);
        assert_eq!(cfg.max_prompt, MAX_PROMPT);
        let text = "é".repeat(600_000);
        assert!(read_prompt(&mut text.as_bytes(), cfg.max_prompt, cfg.max_prompt_chars).is_ok());
        let text = "é".repeat(cfg.max_prompt_chars);
        assert!(read_prompt(&mut text.as_bytes(), cfg.max_prompt, cfg.max_prompt_chars).is_ok());
        let over = format!("{text}!");
        assert_eq!(
            read_prompt(&mut over.as_bytes(), cfg.max_prompt, cfg.max_prompt_chars).unwrap_err(),
            "Codex prompt is 1048577 characters, over the max_prompt_chars limit of 1048576 characters"
        );
        let mut at = "é".as_bytes();
        assert_eq!(read_prompt(&mut at, 2, 1).unwrap(), "é".as_bytes());
        let mut over = "é!".as_bytes();
        assert_eq!(
            read_prompt(&mut over, 2, 1).unwrap_err(),
            "Codex prompt is 3 bytes, over the max_prompt limit of 2 bytes"
        );
    }

    #[test]
    fn login_masking_keeps_both_generations_and_matches_the_longest_value() {
        let root = tempfile::tempdir().unwrap();
        let (cfg, _) = setup(root.path());
        let login = cfg.logins.checked("codex-a").unwrap();
        let mut masker = proc::Masker::default();
        mask_login(&mut masker, &login);
        std::fs::write(
            login.join("auth.json"),
            r#"{"tokens":{"access_token":"a-token-for-tests-new","refresh_token":"another-token"}}"#,
        ).unwrap();
        mask_login(&mut masker, &login);
        assert_eq!(
            masker.line("a-token-for-tests a-token-for-tests-new another-token"),
            "[redacted] [redacted] [redacted]"
        );
    }

    #[test]
    fn diagnostics_only_publish_recognized_lines() {
        for echo in [
            "Error: invalid input 'confidential-project'",
            "Error: invalid input 'confidential-proj",
            r#"Error: invalid input "confidential\u002dproject""#,
            "Error: permission denied: confidential-project",
            "Error: turn/start failed: input rejected 'confidential-project'",
        ] {
            assert_eq!(
                startup_error(echo, "confidential-project", DEFAULT_PROMPT_CHARS),
                None
            );
        }
        let limit =
            "Error: turn/start failed: Input exceeds the maximum length of 1048576 characters.";
        assert_eq!(
            startup_error(limit, "task", DEFAULT_PROMPT_CHARS).as_deref(),
            Some(limit)
        );
        for echo in [
            "Input exceeds the maximum length of 654321 characters.",
            "Error: turn/start failed: Input exceeds the maximum length of 654321 characters.",
            "permission denied",
            "connection refused",
            "failed to start turn",
        ] {
            assert_eq!(startup_error(echo, "task", DEFAULT_PROMPT_CHARS), None);
        }
        assert_eq!(startup_error(limit, limit, DEFAULT_PROMPT_CHARS), None);
        assert_eq!(
            startup_error("user\nprivate prompt\nError: failed to start turn\nnetwork error\nconnection refused\ncleanup complete", "private prompt", DEFAULT_PROMPT_CHARS).unwrap(),
            "Error: failed to start turn\nnetwork error\nconnection refused"
        );
    }

    #[test]
    fn structured_outcomes_keep_the_cause_without_free_form_details() {
        let outcome = |events: &str| {
            let mut parser = Parser::new();
            for line in events.lines() {
                parser.line(line);
            }
            let refusal = parser.refusal_reason();
            let parsed = parser.finish(false, "");
            let message = parsed.error.as_deref().unwrap();
            structured_error(&parsed, refusal, message, DEFAULT_PROMPT_CHARS).unwrap()
        };
        assert_eq!(
            outcome(include_str!("../../fixtures/codex-quota.synthetic.jsonl")),
            "You've hit your usage limit."
        );
        assert_eq!(
            outcome(
                r#"{"type":"error","message":"You've hit your usage limit. Try again in 31415 seconds."}"#
            ),
            "You've hit your usage limit."
        );
        assert_eq!(
            outcome(r#"{"type":"turn.failed","error":{"message":"Request blocked by policy."}}"#),
            "Request blocked by policy."
        );
        assert_eq!(
            outcome(include_str!("../../fixtures/codex-crash.synthetic.jsonl")),
            "stream disconnected before completion: error decoding response body"
        );
        assert_eq!(
            outcome(
                r#"{"type":"turn.failed","error":{"code":"content_policy_violation","message":"private prompt"}}"#
            ),
            "Request blocked by content policy."
        );
        assert_eq!(
            outcome(
                r#"{"type":"turn.failed","error":{"message":"The prompt was flagged as potentially violating policy. private prompt"}}"#
            ),
            "Request blocked by content policy."
        );
    }

    /// A signed-in login and a binding file of `impl-demo#12`, number 1.
    fn setup(root: &Path) -> (Config, PathBuf) {
        let cfg = config(root);
        let login = cfg.logins.create("codex-a").unwrap();
        std::fs::write(
            login.join("auth.json"),
            r#"{"tokens":{"access_token":"a-token-for-tests"}}"#,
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
            "codex-a",
            "--serves",
            "impl-demo#12",
            "--binding",
            binding.to_str().unwrap(),
            "--cwd",
            root.to_str().unwrap(),
            "--model",
            "gpt-5",
        ])
    }

    #[test]
    fn the_arguments_are_read_and_others_are_a_usage_error() {
        let a = Args::parse(&args(&[
            "--account=codex-a",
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
        assert_eq!(a.account.as_deref(), Some("codex-a"));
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
        let i = a.iter().position(|x| x == "codex-a").unwrap();
        a[i] = "codex-b".into();
        assert!(
            check(&cfg, &Args::parse(&a).unwrap())
                .unwrap_err()
                .contains("no login")
        );
        std::fs::remove_file(cfg.logins.dir("codex-a").join("auth.json")).unwrap();
        let err = check(&cfg, &Args::parse(&full(d.path(), &binding)).unwrap()).unwrap_err();
        assert!(err.contains("not signed in"), "{err}");
    }

    /// Under OS confinement (`confined == true`), `<login>/auth.json` is denied so the
    /// binding's private copy authorizes the run. Outside confinement (`confined == false`),
    /// ordinary permission errors fail closed even when a binding copy exists.
    #[test]
    fn a_login_hidden_by_sandbox_runs_on_the_bindings_copy() {
        use std::io::{Error, ErrorKind};

        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("binding");
        std::fs::create_dir(&dir).unwrap();
        let denied = || Err(Error::from(ErrorKind::PermissionDenied));
        assert!(!signed_in_with(denied(), true, &dir).unwrap());
        std::fs::write(
            dir.join("auth.json"),
            r#"{"tokens":{"access_token":"a-token-for-tests"}}"#,
        )
        .unwrap();
        assert!(signed_in_with(denied(), true, &dir).unwrap());
        assert_eq!(
            signed_in_with(denied(), false, &dir).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert!(signed_in_with(Ok(true), false, &dir).unwrap());
        assert!(!signed_in_with(Ok(false), false, &dir).unwrap());
        let invalid = Err(Error::new(ErrorKind::InvalidData, "bad"));
        assert_eq!(
            signed_in_with(invalid, true, &dir).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    integration_case!();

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
}
