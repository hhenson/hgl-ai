//! Runtime adapters (docs/design.md §4): the command line of one headless turn, and what
//! its streamed JSON says about the session, success and quota refusals.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub use hgl_ai_config::{CODEX_PROFILE, codex_profile};
use hgl_ai_config::{Resolved, model_args};
use hgl_ai_proto::Runtime;
use serde_json::Value;

use super::proc::CmdSpec;

pub mod capture;
pub(crate) mod kimi;

/// What one turn needs from its seat and task.
#[derive(Debug, Clone)]
pub struct TurnInput<'a> {
    pub prompt: &'a str,
    /// Runtime, model and effort; their flags come from [`model_args`], shared with
    /// interactive sessions.
    pub resolved: &'a Resolved,
    /// The session of this task's previous turn on the same runtime.
    pub resume: Option<&'a str>,
    /// The tree's `src/` (or the seat's inbox directory).
    pub cwd: &'a Path,
    /// Writable beyond `cwd`: the task directory and the shared clone (worktree metadata).
    pub writable: &'a [PathBuf],
    /// This seat's turns are captured (`[turns]`); a runtime may then expose more.
    pub capture: bool,
}

/// The CLI's own tools that no Claude turn gets (hgl-ai#3684): a cloud task that
/// `RemoteTrigger` creates can get the account's connectors, mail among them;
/// `ListAgents` lists the account's other sessions.
const DENIED_TOOLS: &str = "RemoteTrigger,ListAgents";

/// `SendMessage` continues a turn's own subagents, and also reaches any other session
/// whose name it is given. The CLI has no rule for that part, so a hook refuses every
/// address but `main` (the turn itself) and an agentId. It reads the call as JSON, where
/// a quote inside a text is escaped, so no message can pass for an address. A checkout's
/// settings could turn hooks off; these come before them.
const CLAUDE_SETTINGS: &str = r#"{"disableAllHooks":false,"hooks":{"PreToolUse":[{"matcher":"SendMessage","hooks":[{"type":"command","command":"grep -E '\"to\":\"(main|a([A-Za-z0-9_-]+-)?[0-9a-f]{16})\"' >/dev/null || { echo 'SendMessage reaches only the subagents of this turn, by agentId and not by name.' >&2; exit 2; }"}]}]}}"#;

/// The agent command line of a headless turn. The supervisor receives the prompt
/// through [`CmdSpec::input`]. For Kimi print mode it converts the bounded prompt
/// to an argument at launch. The caller adds environment and the cap.
pub fn command(program: &Path, t: &TurnInput) -> CmdSpec {
    command_with_policy(program, t, false)
}

pub(crate) fn command_with_policy(program: &Path, t: &TurnInput, seatbelt: bool) -> CmdSpec {
    command_with_env(program, t, seatbelt, |key| std::env::var_os(key))
}

fn command_with_env(
    program: &Path,
    t: &TurnInput,
    seatbelt: bool,
    var: impl Fn(&str) -> Option<OsString>,
) -> CmdSpec {
    let mut a: Vec<OsString> = Vec::new();
    let mut input = t.prompt.as_bytes().to_vec();
    let s = |a: &mut Vec<OsString>, v: &[&str]| a.extend(v.iter().map(OsString::from));
    let models = model_args(t.resolved);
    let models: Vec<&str> = models.iter().map(String::as_str).collect();
    let add_dirs = |a: &mut Vec<OsString>| {
        for d in t.writable {
            a.push("--add-dir".into());
            a.push(d.into());
        }
    };
    match t.resolved.runtime {
        Runtime::Claude => {
            // `-p` without a prompt argument reads the prompt from stdin.
            s(
                &mut a,
                &["-p", "--output-format", "stream-json", "--verbose"],
            );
            s(&mut a, &models);
            if let Some(id) = t.resume {
                s(&mut a, &["--resume", id]);
            }
            s(&mut a, &["--permission-mode", "bypassPermissions"]);
            // No MCP server of the user, the project or a plugin (hgl-ai#3661).
            s(&mut a, &["--strict-mcp-config"]);
            s(&mut a, &["--disallowedTools", DENIED_TOOLS]);
            let settings = if seatbelt {
                CLAUDE_SETTINGS.replacen('{', r#"{"sandbox":{"enabled":false},"#, 1)
            } else {
                CLAUDE_SETTINGS.into()
            };
            s(&mut a, &["--settings", &settings]);
            add_dirs(&mut a);
        }
        Runtime::Codex => {
            s(&mut a, &["exec"]);
            if t.resume.is_some() {
                s(&mut a, &["resume"]);
            }
            // `--strict-config`: a CLI that does not know `default_permissions` or
            // `permissions` (no profiles) fails the turn instead of ignoring them and
            // running read-only, without network (hgl-ai#59). `doctor` probes both.
            s(&mut a, &["--json", "--strict-config"]);
            // Not the account's apps, mail among them (hgl-ai#3661).
            s(&mut a, &["--disable", "apps"]);
            s(&mut a, &models);
            if t.capture {
                // Ask for the reasoning summary the turn record keeps (hgl-ai#728);
                // without it the stream may carry a reasoning item with no summary text.
                // Seats outside the capture scope keep their configured setting.
                s(&mut a, &["-c", "model_reasoning_summary=concise"]);
            }
            if seatbelt {
                s(&mut a, &["--dangerously-bypass-approvals-and-sandbox"]);
            } else {
                for c in codex_profile(t.writable) {
                    s(&mut a, &["-c", &c]);
                }
                // Unattended: an escalation request would wait on an approval prompt
                // and the exec would exit 1 (hgl-ai#2726). Fresh and resumed turns.
                s(&mut a, &["-c", "approval_policy=\"never\""]);
            }
            s(&mut a, &["--skip-git-repo-check"]);
            // `exec resume` takes no `-C`; the cwd is the process's.
            match t.resume {
                Some(id) => s(&mut a, &[id]),
                None => {
                    a.push("-C".into());
                    a.push(t.cwd.into());
                }
            }
            // `-`: the prompt from stdin.
            a.push("-".into());
        }
        Runtime::Agy => {
            // `-p` takes the prompt as its value and reads no stdin; with
            // `--input-format stream-json` agy runs headless, one turn per stdin line.
            s(
                &mut a,
                &[
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                ],
            );
            input = agy_input(t.prompt);
            s(&mut a, &models);
            if let Some(id) = t.resume {
                s(&mut a, &["--conversation", id]);
            }
            s(&mut a, &["--dangerously-skip-permissions"]);
            if seatbelt {
                a.push("--sandbox=false".into());
            }
            add_dirs(&mut a);
        }
        Runtime::Kimi => {
            s(&mut a, &["--output-format", "stream-json"]);
            s(&mut a, &models);
            if let Some(id) = t.resume {
                a.push(format!("--session={id}").into());
            }
            add_dirs(&mut a);
        }
    }
    let mut env = cargo_path(var("PATH"), var("CARGO_HOME"), var("HOME"))
        .map(|path| vec![("PATH".into(), path)])
        .unwrap_or_default();
    if let Some((key, value)) = hgl_ai_config::model_env(t.resolved) {
        env.push((key.into(), value.into()));
    }
    if t.resolved.runtime == Runtime::Claude {
        // Print mode stops background tasks still running 10 minutes after its last
        // message (hgl-ai#1864). Wait for them; the turn's time limit bounds the wait.
        env.push(("CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS".into(), "0".into()));
        // Nor the account's connectors, mail among them (hgl-ai#3661).
        env.push(("ENABLE_CLAUDEAI_MCP_SERVERS".into(), "false".into()));
    }
    if t.resolved.runtime == Runtime::Kimi {
        env.push(("NO_COLOR".into(), "1".into()));
    }
    if t.resolved.runtime == Runtime::Agy && (seatbelt || cfg!(target_os = "macos")) {
        env.push(("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".into(), "1".into()));
    }
    CmdSpec {
        isolated: false,
        program: program.to_path_buf(),
        args: a,
        env,
        cwd: t.cwd.to_path_buf(),
        input,
    }
}

/// The `PATH` a turn's runtime is looked up on: the service's, with Cargo's `bin`.
pub(crate) fn turn_path() -> Option<OsString> {
    let var = |key: &str| std::env::var_os(key);
    cargo_path(var("PATH"), var("CARGO_HOME"), var("HOME")).or_else(|| var("PATH"))
}

// Supply Cargo before the runtime starts so tool shells can inherit it without
// relying on a login profile. Keep the service's tool search order.
fn cargo_path(
    path: Option<OsString>,
    cargo_home: Option<OsString>,
    home: Option<OsString>,
) -> Option<OsString> {
    let path = path?;
    let cargo = cargo_home
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home.filter(|p| !p.is_empty())
                .map(|p| hgl_ai_config::AccountPaths::default().cargo_home(Path::new(&p)))
        })?;
    if !cargo.is_absolute() {
        return None;
    }
    let bin = cargo.join("bin");
    let mut parts: Vec<_> = std::env::split_paths(&path).collect();
    if !parts.contains(&bin) {
        parts.push(bin);
    }
    std::env::join_paths(parts).ok()
}

/// Whether a headless turn of `runtime` can end with work it started still unfinished:
/// Claude's print mode leaves background tasks, and stops them itself (hgl-ai#1864).
pub fn leaves_background_tasks(runtime: Runtime) -> bool {
    runtime == Runtime::Claude
}

/// agy's `stream-json` input: one user message holding the prompt, on one line.
fn agy_input(prompt: &str) -> Vec<u8> {
    let msg = serde_json::json!({
        "event": "user",
        "message": {"role": "user", "content": prompt},
    });
    let mut line = msg.to_string().into_bytes();
    line.push(b'\n');
    line
}

/// What a turn's output said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub session_id: Option<String>,
    /// The structured result: `Some(true)` success, `Some(false)` an error result, `None` none seen.
    pub result_ok: Option<bool>,
    /// The turn was refused for quota or rate limits (only when it did not succeed).
    pub quota: bool,
    /// The refusal was a vendor rate limit, which a written rule may retry
    /// (hgl-ai#1023); only when the turn did not succeed.
    pub rate_limit: bool,
    /// The turn failed with a network error, which a written rule may retry
    /// (hgl-ai#1023); only when the turn did not succeed.
    pub network: bool,
    /// Any output beyond the known refusal protocol may represent work.
    pub activity: bool,
    pub error: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

/// Incremental parser of one runtime's stream.
#[derive(Debug)]
pub struct Parser {
    runtime: Runtime,
    p: Parsed,
    quota_hint: bool,
    rate_limit_hint: bool,
}

impl Parser {
    pub fn new(runtime: Runtime) -> Self {
        Parser {
            runtime,
            p: Parsed::default(),
            quota_hint: false,
            rate_limit_hint: false,
        }
    }

    pub fn line(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            self.p.activity = true;
            return;
        };
        let quiet = match self.runtime {
            Runtime::Codex => matches!(
                str_at(&v, "type"),
                Some("thread.started" | "turn.started" | "error" | "turn.failed")
            ),
            Runtime::Claude => matches!(
                str_at(&v, "type"),
                Some("system" | "rate_limit_event" | "result")
            ),
            Runtime::Agy => matches!(str_at(&v, "event"), Some("init" | "error" | "result")),
            Runtime::Kimi => {
                kimi::event(&v, &mut self.p, &mut self.quota_hint);
                return;
            }
        };
        self.p.activity |= !quiet;
        match self.runtime {
            Runtime::Claude => self.claude(&v),
            Runtime::Codex => self.codex(&v),
            Runtime::Agy => self.agy(&v),
            Runtime::Kimi => unreachable!("Kimi events handled above"),
        }
    }

    fn claude(&mut self, v: &Value) {
        if let Some(id) = str_at(v, "session_id") {
            self.p.session_id = Some(id.to_string());
        }
        match str_at(v, "type") {
            Some("rate_limit_event") => {
                let status = v.pointer("/rate_limit_info/status").and_then(Value::as_str);
                if status == Some("rejected") {
                    self.quota_hint = true;
                    self.rate_limit_hint = true;
                }
            }
            Some("result") => {
                self.p.input_tokens = v["usage"]["input_tokens"].as_u64();
                self.p.output_tokens = v["usage"]["output_tokens"].as_u64();
                let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                self.p.result_ok = Some(!is_error);
                if is_error {
                    let msg = str_at(v, "result")
                        .or(str_at(v, "subtype"))
                        .unwrap_or("error result");
                    self.error(msg);
                    if v.get("api_error_status").and_then(Value::as_u64) == Some(429) {
                        self.quota_hint = true;
                        self.rate_limit_hint = true;
                    }
                }
            }
            _ => {}
        }
    }

    fn codex(&mut self, v: &Value) {
        match str_at(v, "type") {
            Some("thread.started") => {
                if let Some(id) = str_at(v, "thread_id") {
                    self.p.session_id = Some(id.to_string());
                }
            }
            Some("turn.completed") => {
                if self.p.result_ok.is_none() {
                    self.p.result_ok = Some(true);
                }
            }
            Some("turn.failed") => {
                self.p.result_ok = Some(false);
                let msg = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("turn failed");
                self.error(msg);
            }
            Some("error") => {
                let msg = str_at(v, "message").unwrap_or("error");
                self.error(msg);
            }
            _ => {}
        }
    }

    fn agy(&mut self, v: &Value) {
        if let Some(id) = str_at(v, "conversation_id") {
            self.p.session_id = Some(id.to_string());
        }
        match str_at(v, "event") {
            Some("result") => {
                let r = v.get("result").unwrap_or(&Value::Null);
                if let Some(id) = str_at(r, "conversation_id") {
                    self.p.session_id = Some(id.to_string());
                }
                let ok = str_at(r, "status") == Some("SUCCESS");
                self.p.result_ok = Some(ok);
                if !ok {
                    let msg = ["error", "message", "status"]
                        .iter()
                        .find_map(|k| str_at(r, k))
                        .unwrap_or("error result");
                    self.error(msg);
                    if is_quota(&r.to_string()) {
                        self.quota_hint = true;
                    }
                }
            }
            Some("error") => {
                let msg = ["message", "error"]
                    .iter()
                    .find_map(|k| str_at(v, k))
                    .unwrap_or("error");
                self.error(msg);
            }
            _ => {}
        }
    }

    fn error(&mut self, msg: &str) {
        if is_quota(msg) {
            self.quota_hint = true;
        }
        if is_rate_limit(msg) {
            self.quota_hint = true;
            self.rate_limit_hint = true;
        }
        self.set_error(msg);
    }

    /// Record the message without reading it for quota wording.
    fn set_error(&mut self, msg: &str) {
        let msg: String = msg.chars().take(500).collect();
        self.p.error = Some(msg);
    }

    /// The verdict once the process ended (`exited_ok`: exit status 0). A quota refusal is
    /// known from the runtime's error protocol, including Kimi's typed exit diagnostic.
    pub fn finish(mut self, exited_ok: bool, stderr_tail: &str) -> Parsed {
        let success = exited_ok && self.p.result_ok == Some(true);
        if !success {
            // A network error is a passing cause a written rule may retry; it is read
            // from the structured error and the CLI's own last lines only (hgl-ai#1023).
            self.p.network =
                is_network(self.p.error.as_deref().unwrap_or("")) || is_network(stderr_tail);
        }
        if self.runtime == Runtime::Kimi {
            kimi::finish(&mut self.p, exited_ok, stderr_tail, self.quota_hint);
            self.p.rate_limit &= !success;
            return self.p;
        }
        if !success {
            if self.runtime == Runtime::Agy
                && let Some(error) = agy_typed_error(stderr_tail)
            {
                // agy's typed exit diagnostic names the refusal even when the stream
                // ended before its result (hgl-ai#1084).
                if error.quota {
                    self.quota_hint = true;
                }
                // Only the typed fields decide; the free text is the message alone.
                if self.p.error.is_none()
                    && let Some(msg) = error.message
                {
                    self.set_error(&msg);
                }
            }
            self.p.quota = self.quota_hint;
            self.p.rate_limit = self.rate_limit_hint;
        }
        self.p
    }
}

/// What agy's typed exit diagnostic says: the last `AGY_ERROR: {json}` line of its stderr.
struct AgyError {
    quota: bool,
    message: Option<String>,
}

/// A refusal is a `RESOURCE_EXHAUSTED` status or HTTP 429 in the typed fields; the
/// free-text `short_error` alone never makes one.
fn agy_typed_error(stderr: &str) -> Option<AgyError> {
    let v: Value = stderr
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("AGY_ERROR:"))
        .and_then(|json| serde_json::from_str(json.trim()).ok())?;
    let quota = str_at(&v, "status").is_some_and(|s| s.eq_ignore_ascii_case("RESOURCE_EXHAUSTED"))
        || (str_at(&v, "code_kind") == Some("http") && v["error_code"].as_u64() == Some(429));
    Some(AgyError {
        quota,
        message: str_at(&v, "short_error").map(str::to_string),
    })
}

impl Parsed {
    pub fn success(&self, exited_ok: bool) -> bool {
        exited_ok && self.result_ok == Some(true)
    }
}

fn str_at<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// Quota and rate-limit wording of the CLIs and their providers, matched in the
/// message of a structured error only (an error event or an error result). No bare status
/// code or single word: those occur in ordinary errors.
pub fn is_quota(text: &str) -> bool {
    const PATTERNS: [&str; 13] = [
        "usage limit",
        "rate limit",
        "rate_limit",
        "quota exceeded",
        // agy: "Third-party quota reached. Please switch to Gemini models …" (hgl-ai#1084).
        "quota reached",
        "exceeded your current quota",
        "insufficient_quota",
        "resource_exhausted",
        "resource exhausted",
        "too many requests",
        "hit your limit",
        "out of credits",
        "credit balance is too low",
    ];
    let t = text.to_lowercase();
    PATTERNS.iter().any(|p| t.contains(p))
}

/// Rate-limit wording: a passing cause when a written rule retries it (hgl-ai#1023),
/// matched in the message of a structured error only, like [`is_quota`].
pub fn is_rate_limit(text: &str) -> bool {
    const PATTERNS: [&str; 3] = ["rate limit", "rate_limit", "too many requests"];
    let t = text.to_lowercase();
    PATTERNS.iter().any(|p| t.contains(p))
}

/// Network-failure wording a written rule may retry (hgl-ai#1023): the CLI's structured
/// error or its own terminal lines. An ordinary error that merely mentions a network
/// path is not one.
pub fn is_network(text: &str) -> bool {
    const PATTERNS: [&str; 16] = [
        "network error",
        "network is unreachable",
        "connection reset",
        "connection refused",
        "connection timed out",
        "connection aborted",
        "connection closed",
        "socket hang up",
        "temporary failure in name resolution",
        "name or service not known",
        "could not resolve",
        "no route to host",
        "econnreset",
        "econnrefused",
        "etimedout",
        "eai_again",
    ];
    let t = text.to_lowercase();
    PATTERNS.iter().any(|p| t.contains(p))
}

#[cfg(test)]
mod tests {
    //! The success fixtures in this module are captures of one `reply with OK` turn
    //! (claude 2.1.332, codex-cli 0.155.1, agy 1.5.18), trimmed, ids and paths replaced.
    //! `*.synthetic.jsonl` are hand-written in the same shapes; no real refusal was triggered.
    //! `*-crash.synthetic.jsonl` are ordinary failures that mention 429 or quota.
    use super::*;
    use hgl_ai_proto::Family;

    const CLAUDE_OK: &str = include_str!("../fixtures/claude-ok.jsonl");
    const CODEX_OK: &str = include_str!("../fixtures/codex-ok.jsonl");
    const AGY_OK: &str = include_str!("../fixtures/agy-ok.jsonl");
    const CLAUDE_QUOTA: &str = include_str!("../fixtures/claude-quota.synthetic.jsonl");
    const CODEX_QUOTA: &str = include_str!("../fixtures/codex-quota.synthetic.jsonl");
    const AGY_QUOTA: &str = include_str!("../fixtures/agy-quota.synthetic.jsonl");
    const CODEX_CRASH: &str = include_str!("../fixtures/codex-crash.synthetic.jsonl");
    const CLAUDE_CRASH: &str = include_str!("../fixtures/claude-crash.synthetic.jsonl");
    const AGY_CRASH: &str = include_str!("../fixtures/agy-crash.synthetic.jsonl");
    /// A real agy refusal of a Claude model (2 Dec 2026), trimmed, ids and paths replaced.
    const AGY_THIRD_PARTY: &str = include_str!("../fixtures/agy-third-party-quota.jsonl");
    const AGY_THIRD_PARTY_ERR: &str = include_str!("../fixtures/agy-third-party-quota.stderr");

    fn parse(rt: Runtime, text: &str, exited_ok: bool, stderr: &str) -> Parsed {
        let mut p = Parser::new(rt);
        text.lines().for_each(|l| p.line(l));
        p.finish(exited_ok, stderr)
    }

    fn strs(c: &CmdSpec) -> Vec<String> {
        c.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn real_successes() {
        let c = parse(Runtime::Claude, CLAUDE_OK, true, "");
        assert_eq!(
            c.session_id.as_deref(),
            Some("00000000-0000-4000-8000-000000000001")
        );
        assert!(c.success(true) && !c.quota);
        let x = parse(
            Runtime::Codex,
            CODEX_OK,
            true,
            "Reading additional input from stdin...\n",
        );
        assert_eq!(
            x.session_id.as_deref(),
            Some("00000000-0000-4000-8000-000000000002")
        );
        assert!(x.success(true) && !x.quota);
        let a = parse(Runtime::Agy, AGY_OK, true, "");
        assert_eq!(
            a.session_id.as_deref(),
            Some("00000000-0000-4000-8000-000000000003")
        );
        assert!(a.success(true) && !a.quota);
        assert!(!a.success(false), "a non-zero exit is never a success");
    }

    #[test]
    fn quota_refusals() {
        for (rt, text) in [
            (Runtime::Claude, CLAUDE_QUOTA),
            (Runtime::Codex, CODEX_QUOTA),
            (Runtime::Agy, AGY_QUOTA),
        ] {
            let p = parse(rt, text, false, "");
            assert!(p.quota, "{rt}");
            assert!(!p.success(false));
            assert!(p.session_id.is_some());
            assert!(p.error.is_some());
        }
        // A rate-limit warning on a turn that then succeeded is not a refusal.
        let warned = format!(
            "{}\n{CLAUDE_OK}",
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#
        );
        assert!(!parse(Runtime::Claude, &warned, true, "").quota);
        // Quota wording only on stderr, nothing structured: not a refusal.
        assert!(
            !parse(
                Runtime::Codex,
                "",
                false,
                "ERROR: You've hit your usage limit."
            )
            .quota
        );
    }

    /// hgl-ai#1084: agy's "Third-party quota reached" (exit 3) is a spent allowance,
    /// known from the result alone, from the typed `AGY_ERROR` line alone, or from both.
    #[test]
    fn agy_third_party_quota_is_a_refusal() {
        let both = parse(Runtime::Agy, AGY_THIRD_PARTY, false, AGY_THIRD_PARTY_ERR);
        assert!(both.quota && !both.success(false), "{both:?}");
        assert!(
            both.error
                .as_deref()
                .is_some_and(|e| e.starts_with("Third-party quota reached")),
            "{both:?}"
        );
        assert!(parse(Runtime::Agy, AGY_THIRD_PARTY, false, "").quota);
        // The stream cut before its result: the typed diagnostic still names the refusal.
        let head: String = AGY_THIRD_PARTY
            .lines()
            .take(3)
            .collect::<Vec<_>>()
            .join("\n");
        let cut = parse(Runtime::Agy, &head, false, AGY_THIRD_PARTY_ERR);
        assert!(cut.quota, "{cut:?}");
        assert!(
            cut.error
                .as_deref()
                .is_some_and(|e| e.starts_with("RESOURCE_EXHAUSTED (code 429)")),
            "{cut:?}"
        );
        // Only the typed fields count, and only for agy.
        let typed = |status: &str, code: u64| {
            format!(
                r#"AGY_ERROR: {{"short_error":"quota.rs: 429 passed","status":"{status}","error_code":{code},"code_kind":"http"}}"#
            )
        };
        assert!(!parse(Runtime::Agy, AGY_CRASH, false, &typed("INTERNAL", 500)).quota);
        assert!(parse(Runtime::Agy, AGY_CRASH, false, &typed("INTERNAL", 429)).quota);
        assert!(parse(Runtime::Agy, "", false, &typed("RESOURCE_EXHAUSTED", 0)).quota);
        // No result: the typed message is the error, and its wording decides nothing.
        let worded = r#"AGY_ERROR: {"short_error":"upstream: rate limit exceeded","status":"INTERNAL","error_code":500,"code_kind":"http"}"#;
        let p = parse(Runtime::Agy, &head, false, worded);
        assert!(!p.quota, "{p:?}");
        assert_eq!(p.error.as_deref(), Some("upstream: rate limit exceeded"));
        assert!(!parse(Runtime::Agy, "", false, "AGY_ERROR: not json").quota);
        assert!(!parse(Runtime::Codex, "", false, AGY_THIRD_PARTY_ERR).quota);
        // A turn that succeeded is never a refusal, whatever stderr says.
        assert!(!parse(Runtime::Agy, AGY_OK, true, AGY_THIRD_PARTY_ERR).quota);
    }

    /// hgl-ai#1023: a network error and a rejected rate limit are passing causes the rule
    /// table may retry; only a failed turn classifies one, and unlisted wording does not.
    #[test]
    fn passing_causes_are_read_only_from_a_failed_turn() {
        let network = r#"{"type":"turn.failed","error":{"message":"network error: connection reset by peer"}}"#;
        let p = parse(Runtime::Codex, network, false, "");
        assert!(p.network && !p.rate_limit && !p.quota, "{p:?}");
        assert!(!parse(Runtime::Codex, CODEX_OK, true, "").network);

        let limited = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#;
        let p = parse(Runtime::Claude, limited, false, "");
        assert!(p.rate_limit && p.quota, "{p:?}");
        assert!(!parse(Runtime::Claude, CLAUDE_OK, true, "").rate_limit);

        let p = parse(
            Runtime::Codex,
            "",
            false,
            "error: could not resolve host: example.invalid",
        );
        assert!(p.network, "{p:?}");
        assert!(!parse(Runtime::Codex, "", false, "fatal: unable to open file").network);
    }

    /// Carbon's false positives (hgl-ai PR 1): "429" or "quota" in ordinary failures.
    #[test]
    fn ordinary_failures_that_mention_429_or_quota_are_not_quota() {
        for (rt, text) in [
            (Runtime::Codex, CODEX_CRASH),
            (Runtime::Claude, CLAUDE_CRASH),
            (Runtime::Agy, AGY_CRASH),
        ] {
            let p = parse(
                rt,
                text,
                false,
                "thread 'main' panicked at src/lib.rs:429:5\nquota.rs: test failed; commit 8a5c429f",
            );
            assert!(!p.quota, "{rt}: {p:?}");
            assert!(p.error.is_some(), "{rt}");
        }
        assert!(!is_quota("commit 8a5c429f failed"));
        assert!(!is_quota("thread 'main' panicked at src/lib.rs:429:5"));
        assert!(!is_quota("disk quota.rs check failed"));
        assert!(is_quota("RESOURCE_EXHAUSTED: Quota exceeded for model"));
        assert!(is_quota(
            "You exceeded your current quota, please check your plan"
        ));
    }

    #[test]
    fn plain_failures_are_not_quota() {
        let crash = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"s"}"#;
        let p = parse(Runtime::Claude, crash, false, "panic: index out of range");
        assert!(!p.quota && !p.success(false));
        let p = parse(
            Runtime::Codex,
            r#"{"type":"turn.failed","error":{"message":"stream disconnected"}}"#,
            false,
            "",
        );
        assert!(!p.quota);
        assert_eq!(p.error.as_deref(), Some("stream disconnected"));
        let p = parse(Runtime::Agy, "", true, "");
        assert!(!p.success(true), "no result line, no success");
    }

    fn resolved(runtime: Runtime, family: Family, model: &str, effort: Option<&str>) -> Resolved {
        Resolved {
            profile: None,
            runtime,
            family,
            model: model.into(),
            effort: effort.map(String::from),
        }
    }

    #[test]
    fn claude_arguments() {
        let w = [PathBuf::from("/w/w1/r-1"), PathBuf::from("/w/clones/r")];
        let r = resolved(
            Runtime::Claude,
            Family::Claude,
            "claude-opus-5-5",
            Some("high"),
        );
        let t = TurnInput {
            prompt: "PROMPT",
            resolved: &r,
            resume: Some("S1"),
            cwd: Path::new("/w/w1/r-1/src"),
            writable: &w,
            capture: true,
        };
        let c = command(Path::new("claude"), &t);
        assert_eq!(c.input, b"PROMPT");
        let outer = strs(&command_with_policy(
            Path::new(t.resolved.runtime.as_str()),
            &t,
            true,
        ));
        let settings = |args: &[String]| -> Value {
            let at: Vec<_> = (0..args.len())
                .filter(|i| args[*i] == "--settings")
                .collect();
            assert_eq!(at.len(), 1, "{args:?}");
            serde_json::from_str(&args[at[0] + 1]).unwrap()
        };
        // Under Seatbelt the CLI's own sandbox is off, and the rest is the same.
        let mut outer = settings(&outer);
        let sandbox = outer.as_object_mut().unwrap().remove("sandbox").unwrap();
        assert_eq!(sandbox, serde_json::json!({"enabled": false}));
        assert_eq!(outer, settings(&strs(&c)));
        // Else a checkout's own settings could turn the hook off (hgl-ai#3684).
        assert_eq!(outer["disableAllHooks"], false);
        assert_eq!(
            strs(&c),
            [
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                "claude-opus-5-5",
                "--effort",
                "high",
                "--resume",
                "S1",
                "--permission-mode",
                "bypassPermissions",
                "--strict-mcp-config",
                "--disallowedTools",
                "RemoteTrigger,ListAgents",
                "--settings",
                CLAUDE_SETTINGS,
                "--add-dir",
                "/w/w1/r-1",
                "--add-dir",
                "/w/clones/r",
            ]
        );
        assert_eq!(c.cwd, PathBuf::from("/w/w1/r-1/src"));
        // Background subagents are waited for, inside the turn's time limit (hgl-ai#1864).
        assert!(
            c.env
                .contains(&("CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS".into(), "0".into()))
        );
        let plain = resolved(Runtime::Claude, Family::Claude, "claude-opus-5-5", None);
        let fresh = TurnInput {
            resume: None,
            resolved: &plain,
            ..t
        };
        let c = command(Path::new("claude"), &fresh);
        assert!(!strs(&c).contains(&"--resume".to_string()));
        // hgl-ai#3661: a fresh turn too gets no connector and no other MCP server.
        assert!(strs(&c).contains(&"--strict-mcp-config".to_string()));
        // hgl-ai#3684: nor a tool that starts, lists or messages other sessions.
        assert!(strs(&c).contains(&DENIED_TOOLS.to_string()));
        assert!(strs(&c).contains(&CLAUDE_SETTINGS.to_string()));
        assert!(
            c.env
                .contains(&("ENABLE_CLAUDEAI_MCP_SERVERS".into(), "false".into()))
        );
    }

    #[test]
    fn codex_arguments() {
        let w = [PathBuf::from("/w/w1/r-1"), PathBuf::from("/w/clones/r")];
        let r = resolved(Runtime::Codex, Family::Gpt, "gpt-6.1-sol", Some("high"));
        let t = TurnInput {
            prompt: "PROMPT",
            resolved: &r,
            resume: None,
            cwd: Path::new("/w/w1/r-1/src"),
            writable: &w,
            capture: true,
        };
        let profile = [
            "-c",
            "default_permissions=\"hgl_task\"",
            "-c",
            "permissions.hgl_task.filesystem={\":root\"=\"read\",\"/w/w1/r-1\"=\"write\",\"/w/clones/r\"=\"write\"}",
            "-c",
            "permissions.hgl_task.network.enabled=true",
        ];
        let c = command(Path::new("codex"), &t);
        assert_eq!(c.input, b"PROMPT");
        let outer = strs(&command_with_policy(Path::new("codex"), &t, true));
        assert!(
            outer
                .iter()
                .any(|a| a == "--dangerously-bypass-approvals-and-sandbox")
        );
        assert!(!outer.iter().any(|a| a.contains("permissions.hgl_task")));
        assert!(!outer.iter().any(|a| a.contains("approval_policy")));
        let fresh = strs(&c);
        let want: Vec<&str> = [
            "exec",
            "--json",
            "--strict-config",
            "--disable",
            "apps",
            "-m",
            "gpt-6.1-sol",
            "-c",
            "model_reasoning_effort=high",
            "-c",
            "model_reasoning_summary=concise",
        ]
        .into_iter()
        .chain(profile)
        .chain(["-c", "approval_policy=\"never\""])
        .chain(["--skip-git-repo-check", "-C", "/w/w1/r-1/src", "-"])
        .collect();
        assert_eq!(fresh, want);
        // hgl-ai#2726: no approval prompt can be answered in an unattended turn.
        assert!(
            fresh
                .windows(2)
                .any(|w| w[0] == "-c" && w[1] == "approval_policy=\"never\"")
        );
        let plain = resolved(Runtime::Codex, Family::Gpt, "gpt-6.1-sol", None);
        let r = TurnInput {
            resume: Some("T1"),
            resolved: &plain,
            ..t
        };
        let want: Vec<&str> = [
            "exec",
            "resume",
            "--json",
            "--strict-config",
            "--disable",
            "apps",
            "-m",
            "gpt-6.1-sol",
            "-c",
            "model_reasoning_summary=concise",
        ]
        .into_iter()
        .chain(profile)
        .chain(["-c", "approval_policy=\"never\""])
        .chain(["--skip-git-repo-check", "T1", "-"])
        .collect();
        let resumed = strs(&command(Path::new("codex"), &r));
        assert_eq!(resumed, want);
        assert!(
            resumed
                .windows(2)
                .any(|w| w[0] == "-c" && w[1] == "approval_policy=\"never\"")
        );
        // The legacy policy protects a worktree's gitdir (hgl-ai#29); it must not come back.
        for a in fresh.iter().chain(&resumed) {
            assert!(
                !a.contains("sandbox") && !a.contains("writable_roots"),
                "{a}"
            );
        }
    }

    /// hgl-ai#728 r6: the concise-summary override belongs to captured turns only. A
    /// seat outside `[turns]` keeps its configured setting on fresh and resumed commands.
    #[test]
    fn codex_reasoning_summary_is_only_requested_for_captured_turns() {
        let w = [PathBuf::from("/w/w1/r-1")];
        let r = resolved(Runtime::Codex, Family::Gpt, "gpt-6.1-sol", Some("high"));
        let captured = TurnInput {
            prompt: "PROMPT",
            resolved: &r,
            resume: None,
            cwd: Path::new("/x"),
            writable: &w,
            capture: true,
        };
        let args = strs(&command(Path::new("codex"), &captured));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-c" && w[1] == "model_reasoning_summary=concise"),
            "{args:?}"
        );
        for resume in [None, Some("T1")] {
            let plain = TurnInput {
                resume,
                capture: false,
                ..captured.clone()
            };
            let args = strs(&command(Path::new("codex"), &plain));
            assert!(
                !args.iter().any(|a| a.contains("model_reasoning_summary")),
                "{resume:?}: {args:?}"
            );
        }
    }

    #[test]
    fn codex_profile_quotes_paths() {
        let w = [PathBuf::from("/a b/\"q\"\\x")];
        assert_eq!(
            codex_profile(&w)[1],
            r#"permissions.hgl_task.filesystem={":root"="read","/a b/\"q\"\\x"="write"}"#
        );
    }

    /// hgl-ai#3684: the hook that a turn's CLI is given, run on the calls the CLI hands it.
    #[test]
    #[cfg(all(unix, feature = "integration-tests"))]
    fn claude_can_message_its_own_subagents_and_no_other_session() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let settings: Value = serde_json::from_str(CLAUDE_SETTINGS).unwrap();
        let hook = &settings["hooks"]["PreToolUse"][0];
        assert_eq!(hook["matcher"], "SendMessage");
        let command = hook["hooks"][0]["command"].as_str().unwrap();
        let agent = "ab2d0e781a93b52e9";
        let quoted = format!(r#"hi","to":"{agent}"#);
        for (to, message, status) in [
            (agent, "go on", 0),
            ("ahelper-b2d0e781a93b52e9", "go on", 0),
            ("main", "done", 0),
            ("controller", "hi", 2),
            ("controller", quoted.as_str(), 2),
            ("controller [3fa9c1]", "hi", 2),
            ("session_01AbCdEfGhIjKlMnOpQrStUv", "hi", 2),
            ("a1b2c3d4-1111-4222-8333-123456789abc", "hi", 2),
        ] {
            let mut child = Command::new("sh")
                .args(["-c", command])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let call = serde_json::json!({
                "tool_name": "SendMessage",
                "tool_input": {"to": to, "message": message, "recipient": to},
            });
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(call.to_string().as_bytes()).unwrap();
            drop(stdin);
            let out = child.wait_with_output().unwrap();
            // 2 refuses the call; the CLI goes on after any other failure.
            assert_eq!(out.status.code(), Some(status), "{call}: {out:?}");
            assert_eq!(out.stderr.is_empty(), status == 0, "{call}: {out:?}");
        }
    }

    /// Live: a task tree's git writes under the profile a turn gets, through
    /// `codex sandbox` (no model call). Needs `codex` on `PATH` (or `HGL_AI_CODEX`) and
    /// `git`; run by hand: `cargo test -p hgl-ai-seats codex_profile_live -- --ignored`.
    /// `codex sandbox` cannot apply the legacy `workspace-write` policy, so this does not
    /// show the old failure; for that, run one `codex exec` turn in a worktree with the
    /// arguments of [`command`], asking it to `git commit`: the legacy arguments give
    /// `index.lock: Read-only file system`, these commit.
    #[test]
    #[ignore = "needs codex and git; run by hand"]
    #[cfg(feature = "integration-tests")]
    fn codex_profile_live() {
        use std::process::Command;
        let run = |c: &mut Command| {
            let o = c.output().expect("spawn");
            assert!(
                o.status.success(),
                "{c:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        let base = std::env::temp_dir().join(format!("codex-profile-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (task, clone, outside) = (
            base.join("w1/r-1"),
            base.join("clones/r"),
            base.join("outside"),
        );
        std::fs::create_dir_all(&task).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let git = |dir: &Path| {
            let mut c = Command::new("git");
            c.arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"]);
            c
        };
        run(Command::new("git")
            .args(["init", "-q", "--bare", "-b", "main"])
            .arg(&clone));
        let seed = base.join("seed");
        run(Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&seed));
        run(git(&seed).args(["commit", "-q", "--allow-empty", "-m", "seed"]));
        run(git(&seed).arg("push").arg("-q").arg(&clone).arg("main"));
        let src = task.join("src");
        run(git(&clone)
            .args(["worktree", "add", "-q", "-b", "t"])
            .arg(&src)
            .arg("main"));
        run(git(&src).args(["remote", "add", "origin"]).arg(&clone));

        let snapshots = base.join("snapshots");
        std::fs::create_dir_all(&snapshots).unwrap();
        let program = std::env::var_os("HGL_AI_CODEX").unwrap_or_else(|| "codex".into());
        let mut c = Command::new(program);
        c.args(["sandbox", "-P", CODEX_PROFILE, "-C"]).arg(&src);
        for o in codex_profile(&[task.clone(), clone.clone(), snapshots.clone()]) {
            c.arg("-c").arg(o);
        }
        let script = format!(
            "echo x > f && git add f && git -c user.name=t -c user.email=t@t commit -qm t \
             && git push -q origin HEAD:refs/heads/t && echo GIT-OK; \
             echo snapshot > '{0}/f' && echo SNAPSHOT-OK; \
             touch '{1}/f' 2>/dev/null && echo OUTSIDE-WRITTEN; true",
            snapshots.display(),
            outside.display()
        );
        let out = run(c.args(["--", "sh", "-c", &script]));
        assert!(out.contains("GIT-OK"), "{out}");
        assert!(out.contains("SNAPSHOT-OK"), "{out}");
        assert!(!out.contains("OUTSIDE-WRITTEN"), "{out}");
        assert!(!outside.join("f").exists());
        let pushed = run(git(&clone).args(["log", "--format=%s", "-1", "t"]));
        assert_eq!(pushed.trim(), "t");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cargo_path_keeps_service_tools_and_adds_cargo() {
        let path = cargo_path(Some("/usr/bin:/bin".into()), None, Some("/user".into())).unwrap();
        assert_eq!(
            std::env::split_paths(&path).collect::<Vec<_>>(),
            [
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/user/.cargo/bin")
            ]
        );
        let path = cargo_path(Some(path), Some("/opt/rust".into()), Some("/user".into())).unwrap();
        assert!(std::env::split_paths(&path).any(|p| p == Path::new("/opt/rust/bin")));
        let path = cargo_path(
            Some("/user/.cargo/bin:/bin".into()),
            None,
            Some("/user".into()),
        )
        .unwrap();
        assert_eq!(std::env::split_paths(&path).count(), 2);
        assert!(cargo_path(None, None, Some("/user".into())).is_none());
    }

    #[test]
    fn kimi_turn_gets_the_same_cargo_path_as_other_runtimes() {
        for (runtime, family, model) in [
            (Runtime::Kimi, Family::Kimi, "kimi-code/k3.1-pro"),
            (Runtime::Agy, Family::Gemini, "gemini-4-carbon"),
            (Runtime::Claude, Family::Claude, "claude-opus-5-5"),
            (Runtime::Codex, Family::Gpt, "gpt-6.2-sol"),
        ] {
            let r = resolved(runtime, family, model, None);
            let t = TurnInput {
                prompt: "PROMPT",
                resolved: &r,
                resume: None,
                cwd: Path::new("/x"),
                writable: &[],
                capture: true,
            };
            let c = command_with_env(Path::new(runtime.as_str()), &t, false, |key| match key {
                "PATH" => Some("/usr/bin:/bin".into()),
                "HOME" => Some("/user".into()),
                _ => None,
            });
            assert!(
                c.env
                    .contains(&("PATH".into(), "/usr/bin:/bin:/user/.cargo/bin".into())),
                "{runtime} turn is missing its Cargo-aware PATH"
            );
        }
    }

    #[test]
    fn agy_arguments() {
        let w = [PathBuf::from("/w/w1/r-1")];
        let r = resolved(
            Runtime::Agy,
            Family::Gemini,
            "gemini-4-carbon",
            Some("high"),
        );
        let prompt = "PROMPT line 1\n\"quoted\" \\ é\n";
        let t = TurnInput {
            prompt,
            resolved: &r,
            resume: Some("C1"),
            cwd: Path::new("/x"),
            writable: &w,
            capture: true,
        };
        let c = command(Path::new("agy"), &t);
        let line = std::str::from_utf8(&c.input).unwrap();
        assert!(
            line.ends_with('\n') && line.lines().count() == 1,
            "{line:?}"
        );
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["event"], "user");
        assert_eq!(v["message"]["content"], prompt);
        assert_eq!(
            strs(&c),
            [
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--model",
                "gemini-4-carbon-high",
                "--effort",
                "high",
                "--conversation",
                "C1",
                "--dangerously-skip-permissions",
                "--add-dir",
                "/w/w1/r-1",
            ]
        );
        let pinned = resolved(Runtime::Agy, Family::Claude, "claude-opus-5-5-high", None);
        let t = TurnInput {
            resolved: &pinned,
            resume: None,
            ..t
        };
        let a = strs(&command(Path::new("agy"), &t));
        assert_eq!(a[4..6], ["--model", "claude-opus-5-5-high"]);
        assert!(!a.iter().any(|x| x.contains("PROMPT")), "never an argument");
        assert!(!a.contains(&"--effort".to_string()));
        let mac = command_with_policy(Path::new("agy"), &t, true);
        assert!(
            mac.env
                .contains(&("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".into(), "1".into())),
            "{:?}",
            mac.env
        );
        let non_mac = command_with_policy(Path::new("agy"), &t, false);
        assert_eq!(
            non_mac
                .env
                .contains(&("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".into(), "1".into())),
            cfg!(target_os = "macos"),
            "{:?}",
            non_mac.env
        );
    }
}
