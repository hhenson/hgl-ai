//! Launch the binding the bridge selected. Cap's own records are on
//! stderr. Stdout and stdin belong to the adaptor.
use crate::{
    Env,
    child::Stop,
    client::{CLIENT_ENV, Client},
    endpoint::{ENDPOINT_ENV, Endpoint, TOKEN_ENV},
    issue::{LAYERS_ENV, REPO_ENV, TURN_ENV},
    job::Job,
    limits::{HELP_ANSWER, Limits, TURN_GIB},
    note_send::TurnHandler,
    redact::{redact, single_line},
    soft_limit,
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{cap, hub::relay::RELAY_ENV};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io::Write,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    process::Command,
    sync::mpsc,
};

pub(crate) mod author;
pub(crate) use author::cargo_home as author_cargo_home;

const HOST_OOM: &str = "host out of memory";
/// Where the provider refused a turn without a message.
const REFUSED: &str = "the provider refused the turn";
/// 128 + SIGKILL, as cap and the adaptor report a killed command.
const KILLED: i32 = 137;

fn file(value: &Value) -> Result<tempfile::NamedTempFile> {
    let f = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(&f, value)?;
    Ok(f)
}

fn with_env(env: &Env, mut cmd: Command) -> Result<Command> {
    let path = env
        .get(OsStr::new("PATH"))
        .context("missing command path")?;
    cmd.env_clear().env("PATH", path).kill_on_drop(true);
    // Do not pass a bridge's hub or forge credentials to a model.
    for key in [
        "HOME",
        "USER",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "TERM",
        "SHELL",
        "XDG_CONFIG_HOME",
        hgl_ai_kit::settings::HOST_FILE_ENV,
    ] {
        if let Some(v) = env.get(OsStr::new(key)) {
            cmd.env(key, v);
        }
    }
    Ok(cmd)
}

fn command(env: &Env, name: &str) -> Result<Command> {
    with_env(env, Command::new(name))
}

/// The refusal of a command of another unit, with its code.
#[derive(Debug, thiserror::Error)]
#[error("{why}")]
pub struct Refusal {
    pub code: String,
    why: String,
}

/// Tree's `in-use`. Without a `holder` tree does not say who has the tree, and that is no
/// word that nobody has it: another command can hold the place's lock for a moment.
#[derive(Debug, thiserror::Error)]
#[error("in-use")]
pub struct InUse {
    pub holder: Option<Value>,
}

/// One command of another unit. Preparation also has its own deadline.
pub async fn request(
    env: &Env,
    program: &str,
    words: &[&str],
    request: &Value,
    stop: &Stop,
) -> Result<Value> {
    let req = file(request)?;
    let mut cmd = command(env, program)?;
    cmd.args(words)
        .arg("--request")
        .arg(req.path())
        .arg("--json");
    answered(cmd, program, words, stop).await
}

/// `hgl-ai tree list --no-size --json`: the row of each tree of this host.
pub async fn trees(env: &Env, stop: &Stop) -> Result<Value> {
    let words = ["tree", "list"];
    let mut cmd = command(env, "hgl-ai")?;
    cmd.args(words).args(["--no-size", "--json"]);
    answered(cmd, "hgl-ai", &words, stop).await
}

pub async fn task_trees(env: &Env, repo: &str, stop: &Stop) -> Result<Value> {
    let words = ["tree", "list"];
    let mut cmd = command(env, "hgl-ai")?;
    cmd.args(words)
        .args(["--kind", "task", "--no-size", "--json"])
        .arg(format!("--repo={repo}"));
    answered(cmd, "hgl-ai", &words, stop).await
}

/// `hgl-ai help --json`: the groups that are installed, as [`crate::groups::listed`] has it.
pub async fn help(env: &Env, stop: &Stop) -> Result<Value> {
    let out = local(env, &["help", "--json"], stop).await?;
    crate::groups::listed(out.status.success(), &out.stdout)
}

/// Start the unit of `group` through `hgl-ai`, for [`crate::groups::started`].
pub async fn group(env: &Env, group: &str, stop: &Stop) -> Result<Output> {
    local(env, &[group, "--help", "--json"], stop).await
}

/// A command of `hgl-ai` that reads the install alone, within `help_answer`.
async fn local(env: &Env, words: &[&str], stop: &Stop) -> Result<Output> {
    let mut cmd = command(env, "hgl-ai")?;
    cmd.args(words);
    crate::child::output(&mut cmd, stop, Some(&HELP_ANSWER))
        .await
        .context("running hgl-ai")?
        .map_err(|why| anyhow::anyhow!("hgl-ai {} {why}", words.join(" ")))
}

/// A started command gave no reliable reply. A make may already have
/// recorded its user, so both turn and follow must attempt release.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Interrupted(String);

fn preparation_limit(words: &[&str]) -> Option<&'static crate::limits::Wait> {
    matches!(words, ["tree", "make"] | ["where"]).then_some(&crate::limits::PREPARE_ANSWER)
}

async fn response(
    mut cmd: Command,
    program: &str,
    words: &[&str],
    stop: &Stop,
) -> Result<(Output, Value)> {
    let operation = format!("{program} {}", words.join(" "));
    let limit = preparation_limit(words);
    let out = crate::child::first(&mut cmd, stop, limit, crate::child::Prefix::All)
        .await
        .map_err(|e| anyhow::anyhow!("running {operation}: {e}"))?
        .map_err(|why| Interrupted(format!("{operation} {why}")))?;
    let value = decode_response(&out, &operation, words == ["tree", "make"], stop)?;
    Ok((out, value))
}

fn decode_response(out: &Output, operation: &str, making: bool, stop: &Stop) -> Result<Value> {
    let lost = |why: &str| {
        let bytes = Limits::read(&stop.env).count(&crate::limits::DIAGNOSTIC_BYTES);
        let stderr = single_line(&String::from_utf8_lossy(&out.stderr), bytes as usize);
        Interrupted(format!(
            "{operation} ({}), bad command response: {why}: {stderr}",
            out.status
        ))
    };
    let value: Value = serde_json::from_slice(&out.stdout).map_err(|e| lost(&e.to_string()))?;
    if making && !out.status.success() && !value["error"].is_string() && !value["code"].is_string()
    {
        return Err(lost("missing refusal").into());
    }
    Ok(value)
}

async fn answered(cmd: Command, program: &str, words: &[&str], stop: &Stop) -> Result<Value> {
    let (out, value) = response(cmd, program, words, stop).await?;
    if !out.status.success() {
        if value["code"] == "in-use" {
            let holder = value.get("holder").filter(|h| h.is_object()).cloned();
            return Err(InUse { holder }.into());
        }
        let why = value["error"].as_str().unwrap_or("command failed");
        if let Some(code) = value["code"].as_str() {
            // Not escaped here: the turn makes its reason one line, once.
            let (code, why) = (code.to_owned(), redact(why));
            return Err(Refusal { code, why }.into());
        }
        bail!("{}", single_line(why, 512));
    }
    Ok(value)
}

/// `hgl-ai tree remove PLACE --json`: its exit code, and its result.
pub async fn remove(env: &Env, key: &str, stop: &Stop) -> Result<(Option<i32>, Value)> {
    let mut cmd = command(env, "hgl-ai")?;
    cmd.args(["tree", "remove", key, "--json"]);
    let (out, value) = response(cmd, "hgl-ai", &["tree", "remove"], stop).await?;
    Ok((out.status.code(), value))
}

fn path(value: &Value) -> Result<PathBuf> {
    let dir = value["dir"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("missing directory")?;
    Ok(std::path::absolute(dir)?)
}

/// Optional `login_files` from a `cmd.seat.where.v1` reply: each is an absolute path on
/// this host, passed verbatim to `cap` as `--grant-read`. Absent or empty grants none.
fn login_files(value: &Value) -> Result<Vec<PathBuf>> {
    let Some(files) = value.get("login_files") else {
        return Ok(Vec::new());
    };
    let files = files.as_array().context("invalid login_files")?;
    files
        .iter()
        .map(|entry| {
            let file = entry
                .as_str()
                .filter(|s| s.starts_with('/') && !s.contains('\0'))
                .context("invalid login_files entry")?;
            Ok(PathBuf::from(file))
        })
        .collect()
}

pub fn task_dir(value: &Value) -> Result<PathBuf> {
    path(value)
}

/// `reads` are directories beside the checkout that the run may read, `login_files` are
/// individual files from `where` granted read-only, and `record` the file for the slice of
/// the run.
fn cap(
    env: &Env,
    j: &Job,
    dir: &Path,
    (cwd, reads): (&Path, &[&Path]),
    (session, login_files): (&Path, &[PathBuf]),
    binding: &Path,
    record: Option<&Path>,
) -> Result<Command> {
    let b = &j.binding;
    // Cap names no control role. Its seat profile is the reviewer's sandbox.
    let profile = if j.control() { "seat" } else { &j.role };
    let limits = Limits::read(env);
    let ask = cap::Ask {
        limit: limits.count(&TURN_GIB) << 30,
        expect: None,
        rank: cap::DEFAULT_RANK,
        time: Some(Duration::from_secs(soft_limit::HARD_SECS)),
    };
    let mut cmd = with_env(env, Command::from(cap::command(OsStr::new("hgl-ai"), &ask)))?;
    cmd.args([
        "--soft-time",
        &format!("{}m", soft_limit::SOFT_MINS),
        "--profile",
        profile,
    ]);
    if let Some(file) = record {
        cmd.arg("--slice-record").arg(file);
    }
    if j.edits() {
        cmd.arg("--writable").arg(cwd);
    }
    cmd.arg("--writable").arg(session);
    // The seat adaptor identifies the binding by the second writable grant.
    if j.role == "implementor" && j.author_cargo(&limits) {
        author::grant(&mut cmd, env, j, &limits, dir, cwd)?;
    }
    for dir in reads {
        cmd.arg("--readable").arg(dir);
    }
    if let Some((dirs, path)) = j.runnable.get().and_then(|p| p.sandbox()) {
        cmd.env("PATH", path);
        for dir in dirs {
            cmd.arg("--readable").arg(dir);
        }
    }
    for file in login_files {
        cmd.arg("--grant-read").arg(file);
    }
    // Agy opens a pseudo-terminal for each command of its agent. Without this the
    // sandbox on Linux refuses it, and the agent can read but not run anything.
    // A debugger opens one for the program that it starts.
    if b.runtime == "agy" || j.debugs() {
        cmd.arg("--terminal");
    }
    cmd.args([
        "--",
        &format!("seat-{}", b.runtime),
        "run",
        "--account",
        &b.account,
        "--serves",
        &j.serves(),
        "--binding",
    ])
    .arg(binding)
    .arg("--cwd")
    .arg(cwd)
    .args(["--model", &b.model]);
    if let Some(effort) = &b.effort {
        cmd.args(["--effort", effort]);
    }
    if let Some(resume) = j.resume() {
        cmd.args(["--resume", resume]);
    }
    cmd.arg("--capture");
    Ok(cmd)
}

#[derive(Default)]
pub struct Run {
    cap_spawned: bool,
    adaptor_output: bool,
    pub launched: bool,
    pub prompt_delivered: bool,
    pub result: Value,
    pub capture: Option<crate::record::Capture>,
    pub usage: Value,
    session: Option<String>,
    pub proof: Option<Value>,
    pub ending: Option<Value>,
    pub error: Option<String>,
    pub quota: bool,
    /// The kernel killed a process of this run, below the run's own limit.
    /// It need not be the one that ended the run.
    host_kill: bool,
}

// cmd.seat.run.v1 permits extra adaptor fields (for example capture).
// Validate the common fields and the variant before taking any evidence.
fn check_line(line: &Value) -> Result<()> {
    for key in ["quota", "rate_limit", "network", "activity", "refused"] {
        ensure!(
            line.get(key).is_none_or(Value::is_boolean),
            "invalid adaptor {key}"
        );
    }
    for key in ["input_tokens", "output_tokens"] {
        ensure!(
            line.get(key).is_none_or(Value::is_u64),
            "invalid adaptor {key}"
        );
    }
    ensure!(
        line.get("result_ok")
            .is_none_or(|v| v.is_boolean() || v.is_null())
            && line
                .get("session_id")
                .is_none_or(|v| v.as_str().is_some_and(|id| !id.is_empty()))
            && line
                .get("error")
                .is_none_or(|v| v.as_str().is_some_and(|s| s.chars().count() <= 500))
            && line.get("resets").is_none_or(|v| v
                .as_str()
                .is_some_and(|s| crate::job::matches(s, r"^[0-9]{8}T[0-9]{6}Z$"))),
        "invalid adaptor fields"
    );
    let valid = match line["line"].as_str() {
        Some("started") => line.get("session_id").is_some(),
        Some("usage") => true,
        Some("limit") => line["quota"] == true || line["rate_limit"] == true,
        Some("result") => {
            let ended = &line["ended"];
            let status = ended.get("status").is_some_and(Value::is_i64);
            let why = ended
                .get("why")
                .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()));
            line.get("result_ok").is_some()
                && (ended.get("status").is_none() || status)
                && (ended.get("why").is_none() || why)
                && match ended["kind"].as_str() {
                    Some("exited") => status,
                    Some("cannot-start" | "spawn-failed") => why,
                    _ => false,
                }
        }
        _ => false,
    };
    ensure!(valid, "invalid adaptor line");
    Ok(())
}

impl Run {
    fn observe(&mut self, line: Value) -> Result<()> {
        ensure!(self.result.is_null(), "line after adaptor result");
        check_line(&line)?;
        self.launched |= line["line"] != "result" || line["ended"]["kind"] == "exited";
        if let Some(id) = line["session_id"].as_str().filter(|s| !s.is_empty()) {
            self.session = Some(id.into());
        }
        for key in ["input_tokens", "output_tokens"] {
            if let Some(n) = line[key].as_u64() {
                // A failed start result can be the only evidence of provider usage.
                self.launched |= n > 0;
                self.usage[key] = json!(n);
            }
        }
        if line["line"] == "result" {
            self.result = line;
        }
        Ok(())
    }
    fn seat_line(&mut self, bytes: Option<&[u8]>) -> Result<()> {
        self.adaptor_output = true;
        let bytes = bytes.context("oversized adaptor line")?;
        self.observe(serde_json::from_slice(bytes).context("invalid adaptor JSON")?)
    }

    // After cap spawns, even a crash before the first line may have left
    // edits. Only a confirmed start failure rules out a writer.
    pub fn can_write(&self) -> bool {
        self.cap_spawned
            && self
                .ending
                .as_ref()
                .is_none_or(|e| e["kind"] != "start-failed")
    }

    pub fn failed(&mut self, e: anyhow::Error) {
        let why = single_line(&e.to_string(), 512);
        if self.ending.is_none() {
            let mut ending =
                json!({"kind":if self.cap_spawned {"crashed"}else{"start-failed"},"why":why});
            let ended = &self.result["ended"];
            if ended["kind"] == "exited"
                && let Some(exit) = ended["status"].as_i64()
            {
                ending["exit"] = json!(exit);
            }
            self.ending = Some(ending);
        }
        self.error = Some(why);
    }

    fn out_of_host_memory(&mut self) -> anyhow::Error {
        self.ending = Some(json!({"kind":"crashed","exit":KILLED,"why":HOST_OOM}));
        anyhow::anyhow!(HOST_OOM)
    }

    fn complete_cap(
        &mut self,
        status: Option<i32>,
        cap: Option<cap::Outcome>,
        diagnostic: Option<String>,
    ) -> Result<i32> {
        let code = status.context("cap killed")?;
        let cap_text = match cap {
            None => {
                // Exit 1 can be a supervisor failure after the command started.
                ensure!(
                    matches!(code, 2 | 125 | 126 | 127),
                    "{}",
                    diagnostic
                        .as_deref()
                        .unwrap_or("cap failed without a result")
                );
                None
            }
            Some(cap) => {
                ensure!(cap.status == code, "missing or mismatched cap status");
                for (hit, limit) in [(cap.memory_limit, "memory"), (cap.time_limit, "time")] {
                    if hit {
                        self.ending = Some(json!({"kind":"limit","limit":limit}));
                        bail!("{limit} limit reached");
                    }
                }
                if !cap.admitted {
                    ensure!(
                        code == 125 && !cap.stopped && cap.command_status.is_none(),
                        "cap stopped or inconsistent"
                    );
                } else {
                    ensure!(
                        !cap.stopped && cap.command_status == Some(code),
                        "cap stopped or inconsistent"
                    );
                    if cap.started != Some(false) {
                        self.host_kill = cap.method == Some(cap::Method::Scope)
                            && cap.oom_kills.is_some_and(|n| n > 0)
                            && cap.local_oom == Some(false);
                        if self.host_kill && code == KILLED {
                            return Err(self.out_of_host_memory());
                        }
                        return Ok(code);
                    }
                }
                cap.text
            }
        };
        ensure!(
            code != 0 && !self.adaptor_output,
            "cap start failure contradicts exit or adaptor output"
        );
        let why = cap_text
            .map(|text| single_line(&text, 512))
            .or(diagnostic)
            .unwrap_or_else(|| format!("cap did not start the command (exit {code})"));
        self.ending = Some(json!({"kind":"start-failed","why":why}));
        bail!("{why}");
    }
    /// The run is reported as one that did not start.
    fn not_started(&self) -> bool {
        let ending = self.ending.as_ref();
        ending.is_some_and(|ending| ending["kind"] == "start-failed")
    }
    /// Cap says that it ran no adaptor, or the adaptor that it ran no model, whatever else
    /// ended the run, and nothing contradicts it: no model read the prompt. `code` is cap's
    /// own exit.
    fn unread(&self, code: Option<i32>, cap: Option<&cap::Outcome>) -> bool {
        let (Some(code), Some(cap)) = (code, cap) else {
            return false;
        };
        if code == 0 || cap.status != code || cap.stopped || self.launched {
            return false;
        }
        if !cap.admitted {
            return code == 125
                && cap.command_status.is_none()
                && !cap.memory_limit
                && !cap.time_limit
                && !self.adaptor_output;
        }
        if cap.command_status != Some(code) {
            return false;
        }
        if cap.started == Some(false) {
            return !self.adaptor_output;
        }
        let ended = self.result["ended"]["kind"].as_str();
        matches!(ended, Some("cannot-start" | "spawn-failed"))
    }
    fn validate_adaptor(&mut self, code: i32) -> Result<()> {
        let r = &self.result;
        ensure!(r["line"] == "result", "missing adaptor result");
        if let Some("cannot-start" | "spawn-failed") = r["ended"]["kind"].as_str() {
            let why = single_line(
                r["ended"]["why"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("cannot start"),
                512,
            );
            self.ending = Some(json!({"kind":"start-failed","why":why}));
            bail!("{why}");
        }
        if r["quota"] == true {
            ensure!(
                code == 1
                    && r["ended"]["kind"] == "exited"
                    && matches!(r.get("result_ok"), Some(Value::Bool(false) | Value::Null)),
                "inconsistent quota result"
            );
            self.quota = true;
            return Ok(());
        }
        if code == 1
            && (r["result_ok"] != true || r["ended"]["status"].as_i64().is_some_and(|s| s > 0))
        {
            // The vendor can give a result and then exit unsuccessfully.
            // Both kinds of failure can leave a resumable session.
            return Ok(());
        }
        ensure!(
            code == 0
                && r["result_ok"] == true
                && r["ended"]["kind"] == "exited"
                && r["ended"]["status"] == 0
                && r["refused"] != true
                && self.session.is_some(),
            "inconsistent adaptor result"
        );
        Ok(())
    }

    fn model_outcome(&mut self, code: i32) -> Result<()> {
        if self.quota {
            return Ok(());
        }
        if self.result["refused"] == true {
            let said = self.result["error"].as_str().map(str::trim);
            let said = said.filter(|s| !s.is_empty()).unwrap_or(REFUSED);
            // As the provider said it: neither a crash nor a spent allowance (hgl-ai#4657).
            self.ending = Some(json!({"kind":"refused","why":single_line(said, 512)}));
            bail!("{}", redact(said));
        }
        // The adaptor outlived the vendor CLI and reported its status.
        if self.host_kill && self.result["ended"]["status"] == KILLED {
            return Err(self.out_of_host_memory());
        }
        let r = &self.result;
        ensure!(
            code == 0,
            "{}",
            single_line(
                r["error"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("no successful model result"),
                500
            )
        );
        Ok(())
    }
}

#[derive(Default)]
struct CapStderr {
    result: Option<cap::Outcome>,
    diagnostic: Option<String>,
}

impl CapStderr {
    fn line(&mut self, bytes: Option<&[u8]>, tx: &mpsc::Sender<soft_limit::Passed>) -> Result<()> {
        let Some(bytes) = bytes else { return Ok(()) };
        if let Ok(text) = std::str::from_utf8(bytes)
            && let Some(parsed) = cap::read_line(text)
        {
            match parsed {
                cap::Line::Soft(soft) => {
                    let _ = tx.try_send(soft_limit::Passed::from_soft(&soft));
                }
                cap::Line::Waiting(_) => {}
                cap::Line::Result(outcome) => {
                    ensure!(self.result.is_none(), "duplicate cap result");
                    self.result = Some(outcome);
                }
            }
            return Ok(());
        }
        let text = String::from_utf8_lossy(bytes);
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            if v["cap"] == "result" {
                bail!("invalid cap result");
            }
        } else if !text.trim().is_empty() {
            self.diagnostic = Some(single_line(text.trim(), 512));
        }
        Ok(())
    }
}

// Keep draining after an overlong line. A full pipe must never prevent
// the child from exiting or hide its final record.
async fn lines(
    stream: impl AsyncRead + Unpin,
    mut take: impl FnMut(Option<&[u8]>) -> Result<()>,
) -> Result<()> {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    let mut oversized = false;
    let mut error = Ok(());
    loop {
        let bytes = reader.fill_buf().await?;
        if bytes.is_empty() {
            break;
        }
        let n = bytes
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |p| p + 1);
        oversized |= buf.len() + n > 1 << 20;
        if !oversized {
            buf.extend_from_slice(&bytes[..n]);
        }
        if bytes[n - 1] == b'\n' {
            if let Err(e) = take((!oversized).then_some(buf.as_slice())) {
                error = Err(e);
            }
            oversized = false;
            buf.clear();
        }
        reader.consume(n);
    }
    if oversized || !buf.is_empty() {
        take((!oversized).then_some(buf.as_slice()))?;
    }
    error
}

/// The failure of a launch that the controller ended before cap was started.
fn unless_ended(control: &soft_limit::Control<'_>, run: &mut Run) -> Result<()> {
    if let Some((why, ending)) = control.ended() {
        run.ending = Some(ending);
        bail!("{why}");
    }
    Ok(())
}

/// The binding's session directory, login files and temporary binding file, resolved before
/// the prompt so `programs` can reject any overlap with the real session directory.
pub struct Session {
    dir: PathBuf,
    login_files: Vec<PathBuf>,
    binding: tempfile::NamedTempFile,
}

impl Session {
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

fn check_prompt_size(env: &Env, j: &Job, prompt: &str) -> Result<()> {
    let limit = crate::review::prompt_limit(env, &j.binding.runtime)?;
    let size = crate::review::PromptSize::of(prompt);
    ensure!(
        limit.accepts(size),
        "The prompt is too large for {} at {size}, over the limit of {limit}.",
        j.binding.runtime
    );
    Ok(())
}

pub async fn session(
    env: &Env,
    handler: &TurnHandler<'_>,
    dir: &Path,
    control: &mut soft_limit::Control<'_>,
    run: &mut Run,
) -> Result<Session> {
    let j = handler.job;
    let copy = j.copy();
    let stop = control.stop.clone();
    let where_ = control
        .step(request(
            env,
            &format!("seat-{}", j.binding.runtime),
            &["where"],
            &json!({"account":j.binding.account,"binding":copy}),
            &stop,
        ))
        .await;
    unless_ended(control, run)?;
    let where_ = where_?;
    let mut session = path(&where_)?;
    let login_files = login_files(&where_)?;
    let binding = file(&copy)?;
    let cwd = &handler.trees.checkout;
    if !j.edits() {
        session = session
            .canonicalize()
            .context("missing binding directory")?;
        let mut apart = vec![dir.to_owned(), cwd.clone()];
        if j.review.is_some() {
            let git = &handler.trees.git;
            let git_dir = git
                .checkout_git_dir(cwd)?
                .context("missing Git directory")?;
            let common = control
                .step(git.stoppable_bytes(
                    cwd,
                    ["rev-parse", "--path-format=absolute", "--git-common-dir"],
                ))
                .await;
            unless_ended(control, run)?;
            let common = common?;
            let common = OsStr::from_bytes(
                common
                    .strip_suffix(b"\n")
                    .context("missing common Git directory")?,
            );
            apart.extend([git_dir, Path::new(common).canonicalize()?]);
        }
        ensure!(
            session.is_dir()
                && apart
                    .iter()
                    .all(|path| !session.starts_with(path) && !path.starts_with(&session)),
            "reviewer session overlaps the task tree"
        );
    }
    Ok(Session {
        dir: session,
        login_files,
        binding,
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn launch(
    env: &Env,
    handler: &TurnHandler<'_>,
    dir: &Path,
    prompt: String,
    idle: crate::run_lock::Idle,
    out: &mut dyn Write,
    control: &mut soft_limit::Control<'_>,
    run: &mut Run,
) -> Result<()> {
    check_prompt_size(env, handler.job, &prompt)?;
    let session = session(env, handler, dir, control, run).await?;
    run_with(env, handler, dir, session, prompt, idle, out, control, run).await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_with(
    env: &Env,
    handler: &TurnHandler<'_>,
    dir: &Path,
    session: Session,
    prompt: String,
    idle: crate::run_lock::Idle,
    out: &mut dyn Write,
    control: &mut soft_limit::Control<'_>,
    run: &mut Run,
) -> Result<()> {
    let j = handler.job;
    check_prompt_size(env, j, &prompt)?;
    let cwd = &handler.trees.checkout;
    let output = j.debugs().then(|| crate::debug::output(dir, cwd)).flatten();
    let history = crate::prompt::existing_history_dir(dir, &j.seat);
    #[cfg(target_os = "linux")]
    let record = Some(idle.slice_record()?);
    #[cfg(not(target_os = "linux"))]
    let record: Option<PathBuf> = None;
    let client = Client::of(env);
    let reads = [
        output.as_deref(),
        history.as_deref(),
        client.as_ref().map(Client::dir),
    ];
    let reads: Vec<_> = reads.into_iter().flatten().collect();
    let mut cmd = cap(
        env,
        j,
        dir,
        (cwd.as_path(), &reads),
        (&session.dir, &session.login_files),
        session.binding.path(),
        record.as_deref(),
    )?;
    let endpoint = Endpoint::bind().await?;
    cmd.env("HGL_AI_SEAT", j.serves())
        .env("HGL_AI_ROLE", &j.role)
        .env("HGL_AI_TASK_DIR", dir)
        .env("HGL_AI_TURN", &j.turn_id)
        .env(
            "HGL_AI_NOTE_KIND",
            j.items()[0].note["env"]["kind"].as_str().unwrap(),
        )
        .env(ENDPOINT_ENV, endpoint.address())
        .env(TOKEN_ENV, endpoint.token())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(client) = &client {
        cmd.env(CLIENT_ENV, client.program());
    }
    if j.writes() {
        cmd.env("HGL_AI_NOTE_ROUTES_READY", "1");
    }
    let bridge = control.bridge.clone();
    if bridge.is_some() {
        cmd.env(RELAY_ENV, endpoint.address());
        // Where the run may propose an issue: a control seat only for a layer.
        if j.has_lines() {
            if let Some(plan) = j.lines.get() {
                cmd.env(TURN_ENV, &j.turn_id)
                    .env(LAYERS_ENV, plan.env_json());
            }
        } else if !j.control() {
            cmd.env(TURN_ENV, &j.turn_id).env(REPO_ENV, j.repo());
        }
    }
    // Nothing waits from here to the spawn. A later end stops the run.
    control.heard().await;
    unless_ended(control, run)?;
    idle.give(&mut cmd)?;
    control.watch = soft_limit::Sample::now();
    let child = cmd.spawn();
    // From here only the run holds its lock.
    drop(cmd);
    let mut child = child.context("launching capped adaptor")?;
    run.cap_spawned = true;
    let pid = child.id().unwrap() as i32;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut cap_stderr = CapStderr::default();
    let (tx, limits) = mpsc::channel(8);
    let stop = || {
        // Cap and the command are a new process group. Cap owns reaping
        // and escalation. Do not return and start git until the run exits.
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
    };
    let marked = std::cell::Cell::new(None);
    let marks = &marked;
    let turn = async {
        let write = async move {
            stdin.write_all(prompt.as_bytes()).await?;
            stdin.flush().await?;
            // The adaptor has all of the prompt, and starts no model before its end, which is
            // when `stdin` closes. Only now can a model be shown the merge.
            if j.writes() {
                let mark = handler.trees.mark_merge(dir, (true, false));
                marks.set(Some(mark.inspect_err(|_| stop())?));
            }
            drop(stdin);
            anyhow::Ok(())
        };
        let seat = lines(stdout, |line| run.seat_line(line));
        let cap = lines(stderr, |line| cap_stderr.line(line, &tx));
        tokio::join!(child.wait(), write, seat, cap)
    };
    let ((status, written, seat, cap), end) = tokio::select! {
        done=control.beside(turn,limits,out,stop)=>done,
        err=endpoint.serve(handler,bridge.as_ref())=>{stop();child.wait().await?;err?;bail!("listener stopped");}
    };
    // Of two cap results neither is proof.
    let timed_out = cap.is_ok() && cap_stderr.result.as_ref().is_some_and(|c| c.time_limit);
    let end = control.settle(end, timed_out);
    let exit = status.as_ref().ok().and_then(|status| status.code());
    let unread = cap.is_ok() && seat.is_ok() && run.unread(exit, cap_stderr.result.as_ref());
    let ended = (|| -> Result<i32> {
        if let Some(reason) = end {
            run.ending = Some(json!({"kind":"controller-ended","reason":reason}));
            bail!("controller ended: {reason}");
        }
        // Reject duplicate cap results before interpreting a single one.
        cap?;
        // A hard limit can truncate the adaptor stream.
        let code = run.complete_cap(status?.code(), cap_stderr.result, cap_stderr.diagnostic)?;
        seat?;
        run.validate_adaptor(code)?;
        Ok(code)
    })();
    // A start that failed with usage can have shown it: the mark stays.
    let unread = unread || (run.not_started() && !run.launched);
    if let (true, Some(before)) = (unread, marked.get()) {
        handler.trees.mark_merge(dir, before)?;
    }
    run.prompt_delivered = written.is_ok() && run.launched && !unread;
    let code = ended?;
    // A model can give a result and then exit unsuccessfully.
    if run.result["result_ok"] == true {
        written?;
    }
    // Keep the validated session even if the model reported failure.
    // Only result_ok=true can prove a task-only binding.
    run.proof = run.session.as_ref().map(|id| {
        // The adaptor tags its vendor id under this binding's session name.
        let session = if j.edits() {
            id.clone()
        } else {
            j.session_name()
        };
        json!({"session":session,"result_ok":run.result["result_ok"]})
    });
    run.model_outcome(code)?;
    run.capture = crate::record::capture(&session.dir, &run.result);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_files_follows_the_seat_where_contract() {
        let where_ok = |name: &str| {
            crate::job::contract(&format!("seat/cmd.seat.where.v1.examples/ok/{name}.json"))
                ["result"]
                .take()
        };
        let where_bad = |name: &str| {
            crate::job::contract(&format!("seat/cmd.seat.where.v1.examples/bad/{name}.json"))
                ["result"]
                .take()
        };

        assert!(login_files(&where_ok("where")).unwrap().is_empty());
        assert!(login_files(&where_ok("no-login-files")).unwrap().is_empty());
        let ok = where_ok("login-files");
        let expected: Vec<PathBuf> = ok["login_files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| PathBuf::from(v.as_str().unwrap()))
            .collect();
        assert_eq!(login_files(&ok).unwrap(), expected);

        assert!(login_files(&where_bad("login-files-not-a-list")).is_err());
        assert!(login_files(&where_bad("login-file-relative")).is_err());
        for bad in [
            json!({"dir":"d","login_files":null}),
            json!({"dir":"d","login_files":[123]}),
            json!({"dir":"d","login_files":[""]}),
            json!({"dir":"d","login_files":["/a\0b"]}),
        ] {
            assert!(login_files(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_authors_kimi_prompt_uses_the_adaptors_limit() {
        let host = crate::limits::HostFile::new();
        let mut v = crate::job::example("assign");
        v["binding"]["runtime"] = json!("kimi");
        let job = Job::parse(&v).unwrap();
        check_prompt_size(&host.env, &job, &"x".repeat(100 * 1024)).unwrap();
        let why = check_prompt_size(&host.env, &job, &"x".repeat(100 * 1024 + 1))
            .unwrap_err()
            .to_string();
        assert!(
            why.contains("too large for kimi") && why.contains("102400 bytes"),
            "{why}"
        );
    }

    #[test]
    fn only_a_lost_make_reply_requires_release_after_failure() {
        use std::os::unix::process::ExitStatusExt as _;
        let host = crate::limits::HostFile::new();
        let stop = Stop::new(&host.env);
        let mut out = Output {
            status: std::process::ExitStatus::from_raw(17 << 8),
            stdout: vec![],
            stderr: b"broken reply".to_vec(),
        };
        for reply in ["", "{", "{}"] {
            out.stdout = reply.as_bytes().to_vec();
            let error = decode_response(&out, "tree make", true, &stop).unwrap_err();
            assert!(error.is::<Interrupted>());
            assert!(error.to_string().contains("broken reply"));
        }
        out.stdout = br#"{"code":"in-use","error":"held"}"#.to_vec();
        let refusal = decode_response(&out, "tree make", true, &stop).unwrap();
        assert_eq!(refusal["code"], "in-use");
    }

    #[tokio::test(start_paused = true)]
    async fn both_preparation_commands_use_the_configured_deadline() {
        let host = crate::limits::HostFile::new();
        host.roles("prepare_answer = \"7s\"");
        let stop = Stop::new(&host.env);
        for words in [&["tree", "make"][..], &["where"]] {
            let limit = preparation_limit(words).expect("preparation deadline");
            let deadline = crate::child::over(&stop, Some(limit));
            tokio::pin!(deadline);
            assert!(futures::poll!(&mut deadline).is_pending());
            tokio::time::advance(std::time::Duration::from_secs(7)).await;
            assert!(deadline.await.contains("prepare_answer is 7s"));
        }
    }

    #[tokio::test]
    async fn an_oversized_line_fails_but_the_pipe_is_drained() {
        let s = format!(
            "{}\n{{\"line\":\"usage\",\"input_tokens\":8}}\n",
            "x".repeat(1 << 20)
        );
        let mut run = Run::default();
        lines(s.as_bytes(), |line| run.seat_line(line))
            .await
            .unwrap_err();
        assert_eq!(run.usage["input_tokens"], 8);
    }
    #[tokio::test]
    async fn no_output_after_the_result_even_without_a_newline() {
        for suffix in [
            "garbage",
            "null\n",
            "\n",
            "{\"line\":\"result\"}\n",
            &"x".repeat((1 << 20) + 1),
        ] {
            let data = format!(
                "{{\"line\":\"result\",\"result_ok\":true,\"ended\":{{\"kind\":\"exited\",\"status\":0}}}}\n{suffix}"
            );
            let mut run = Run::default();
            assert!(
                lines(data.as_bytes(), |line| run.seat_line(line))
                    .await
                    .is_err()
            );
        }
    }
    fn outcome(status: i32) -> cap::Outcome {
        cap::Outcome {
            status,
            command_status: Some(status),
            admitted: true,
            waited_ms: 0,
            method: None,
            memory_limit: false,
            time_limit: false,
            stopped: false,
            killed: None,
            oom_kills: None,
            local_oom: None,
            scope_kills_reported: None,
            peak_bytes: None,
            held_peak_bytes: None,
            mem_bytes: None,
            started: None,
            forwarded: None,
            text: None,
        }
    }

    #[test]
    fn hard_limits_take_precedence_over_a_reported_non_start() {
        for (limit, code) in [("memory", 137), ("time", 143)] {
            let mut run = Run::default();
            let cap = cap::Outcome {
                started: Some(false),
                memory_limit: limit == "memory",
                time_limit: limit == "time",
                ..outcome(code)
            };
            assert!(run.unread(Some(code), Some(&cap)));
            run.complete_cap(Some(code), Some(cap), None).unwrap_err();
            assert_eq!(run.ending.unwrap(), json!({"kind":"limit","limit":limit}));
        }
    }
    #[test]
    fn contradictory_non_starts_are_crashes() {
        for (code, command, stopped) in [(0, 0, false), (143, 143, true), (1, 2, false)] {
            let mut run = Run {
                cap_spawned: true,
                ..Run::default()
            };
            let cap = cap::Outcome {
                started: Some(false),
                command_status: Some(command),
                stopped,
                ..outcome(code)
            };
            assert!(!run.unread(Some(code), Some(&cap)));
            let err = run.complete_cap(Some(code), Some(cap), None).unwrap_err();
            run.failed(err);
            assert_eq!(run.ending.unwrap()["kind"], "crashed");
        }
    }
    #[test]
    fn a_non_start_beside_usage_or_another_exit_is_no_proof() {
        for (started, tokens, exit, command, unread) in [
            (true, 0, 1, 1, true),
            (true, 8, 1, 1, false),
            (true, 0, 2, 1, false),
            (true, 0, 1, 2, false),
            (false, 0, 1, 1, false),
            (false, 8, 1, 1, false),
        ] {
            let mut run = Run {
                adaptor_output: true,
                ..Run::default()
            };
            let line = json!({"line":"result","result_ok":false,"input_tokens":tokens,
                "ended":{"kind":"spawn-failed","why":"waiting failed"}});
            run.observe(line).unwrap();
            let cap = cap::Outcome {
                started: Some(started),
                command_status: Some(command),
                ..outcome(1)
            };
            assert_eq!(
                run.unread(Some(exit), Some(&cap)),
                unread,
                "{started} {tokens} {exit} {command}"
            );
        }
    }
    #[test]
    fn a_stop_at_the_time_limit_is_not_success() {
        let mut run = Run::default();
        let cap = cap::Outcome {
            time_limit: true,
            ..outcome(143)
        };
        assert!(run.complete_cap(Some(143), Some(cap), None).is_err());
        assert_eq!(run.ending.unwrap()["limit"], "time");
    }

    /// A run as [`launch`] judges it: cap's status and result, then the adaptor's line.
    fn judged(code: i32, cap: Option<cap::Outcome>, ended: Option<i32>) -> Run {
        let mut run = Run {
            cap_spawned: true,
            ..Run::default()
        };
        if let Some(status) = ended {
            run.observe(
                json!({"line":"result","session_id":"s","result_ok":status==0,
                "ended":{"kind":"exited","status":status}}),
            )
            .unwrap();
        }
        let done = run.complete_cap(Some(code), cap, None).and_then(|code| {
            run.validate_adaptor(code)?;
            run.model_outcome(code)
        });
        if let Err(e) = done {
            run.failed(e);
        }
        run
    }

    fn scope(code: i32, oom_kills: u64) -> cap::Outcome {
        cap::Outcome {
            started: Some(true),
            method: Some(cap::Method::Scope),
            oom_kills: Some(oom_kills),
            local_oom: Some(false),
            ..outcome(code)
        }
    }

    #[test]
    fn exit_125_is_a_non_start_only_without_a_result() {
        let run = judged(125, None, None);
        assert_eq!(run.ending.unwrap()["kind"], "start-failed");
        let mut run = Run::default();
        assert_eq!(
            run.complete_cap(Some(125), Some(scope(125, 0)), None)
                .unwrap(),
            125
        );
        assert!(run.ending.is_none());
    }

    #[tokio::test]
    async fn cap_stderr_uses_the_kit_client_for_v2_v3_and_errors() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut stderr = CapStderr::default();
        let data = concat!(
            "{\"cap\":\"waiting\",\"why\":\"available\",\"ask\":1024,\"counted\":0,\"total\":2048,\"available\":512,\"ahead\":0,\"waited_ms\":1000}\n",
            "{\"cap\":\"soft\",\"limit\":\"time\",\"soft\":\"90m\",\"hard_at_ms\":70000}\n",
            "{\"other\":\"json\"}\n",
            "{\"cap\":\"result\",\"status\":125,\"admitted\":false,\"waited_ms\":1800000,\"memory_limit\":false,\"time_limit\":false,\"stopped\":false,\"text\":\"hgl-ai cap: alone on the host\"}\n",
        );
        lines(data.as_bytes(), |line| stderr.line(line, &tx))
            .await
            .unwrap();
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
        assert!(stderr.diagnostic.is_none());
        let cap = stderr.result.expect("v3 not-admitted result");
        assert!(!cap.admitted);

        let mut run = Run {
            cap_spawned: true,
            ..Run::default()
        };
        assert!(run.unread(Some(125), Some(&cap)));
        let err = run.complete_cap(Some(125), Some(cap), None).unwrap_err();
        run.failed(err);
        assert_eq!(
            run.ending.as_ref().unwrap(),
            &json!({"kind":"start-failed","why":"hgl-ai cap: alone on the host"})
        );
        assert!(!run.can_write());

        // A malformed cap result line fails the stream rather than looking like a missing result.
        let mut bad = CapStderr::default();
        let invalid = b"{\"cap\":\"result\",\"status\":125,\"command_status\":126,\"memory_limit\":false,\"time_limit\":false,\"stopped\":false}\n";
        let err = lines(invalid.as_slice(), |line| bad.line(line, &tx))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid cap result"), "{err}");

        // A waiting line followed by a plain-text error preserves the diagnostic.
        let mut waiting_err = CapStderr::default();
        let data = concat!(
            "{\"cap\":\"waiting\",\"why\":\"line\",\"ask\":1024,\"counted\":1024,\"total\":2048,\"available\":1024,\"ahead\":1,\"waited_ms\":0}\n",
            "hgl-ai cap: stopped while it waited for the host; the command did not run\n",
        );
        lines(data.as_bytes(), |line| waiting_err.line(line, &tx))
            .await
            .unwrap();
        assert!(waiting_err.result.is_none());
        assert_eq!(
            waiting_err.diagnostic.as_deref(),
            Some("hgl-ai cap: stopped while it waited for the host; the command did not run")
        );
    }

    #[test]
    fn a_run_the_kernel_killed_below_its_limit_names_the_host_memory() {
        // The adaptor itself, before and after its result, and the vendor CLI under it.
        for (code, ended) in [(137, None), (137, Some(0)), (1, Some(137))] {
            let run = judged(code, Some(scope(code, 1)), ended);
            assert_eq!(
                run.ending.as_ref().unwrap(),
                &json!({"kind":"crashed","exit":137,"why":"host out of memory"}),
                "{code} {ended:?}"
            );
            assert_eq!(run.error.as_deref(), Some("host out of memory"));
            assert!(run.can_write());
        }
    }

    /// A run whose adaptor ended with `fields` in its result, and exit 1.
    fn refused(fields: Value) -> Run {
        let mut run = Run {
            cap_spawned: true,
            ..Run::default()
        };
        let mut line = json!({"line":"result","session_id":"s","result_ok":false,
            "output_tokens":9,"ended":{"kind":"exited","status":1}});
        for (key, value) in fields.as_object().unwrap() {
            line[key] = value.clone();
        }
        run.observe(line).unwrap();
        run.complete_cap(Some(1), Some(scope(1, 0)), None).unwrap();
        let done = run.validate_adaptor(1).and_then(|()| run.model_outcome(1));
        if let Err(e) = done {
            run.failed(e);
        }
        run
    }

    #[test]
    fn a_refusal_of_the_provider_keeps_its_message_and_is_no_crash() {
        let flagged = "This content was flagged.";
        let run = refused(json!({"refused":true,"error":flagged}));
        assert_eq!(
            run.ending.as_ref().unwrap(),
            &json!({"kind":"refused","why":flagged})
        );
        assert_eq!(run.error.as_deref(), Some(flagged));
        assert!(run.can_write());

        let secret = "synthetic".repeat(4);
        let said = format!("Refused:\nBearer {secret} {}", "é".repeat(400));
        let run = refused(json!({"refused":true,"error":said}));
        let why = run.ending.unwrap()["why"].as_str().unwrap().to_owned();
        assert!(why.starts_with(r"Refused:\n") && why.len() <= 512, "{why}");
        assert!(!why.contains(&secret), "{why}");
        assert!(!run.error.unwrap().contains(&secret));

        for silent in [json!({"refused":true}), json!({"refused":true,"error":" "})] {
            let why = json!({"kind":"refused","why":REFUSED});
            assert_eq!(refused(silent).ending.unwrap(), why);
        }
    }

    #[test]
    fn an_ordinary_failure_and_a_spent_allowance_are_no_refusal() {
        let run = refused(json!({"error":"connection lost"}));
        assert_eq!(
            run.ending.unwrap(),
            json!({"kind":"crashed","exit":1,"why":"connection lost"})
        );
        let run = refused(json!({"quota":true,"refused":true,"error":"no allowance"}));
        assert!(run.quota && run.ending.is_none() && run.error.is_none());
    }

    #[test]
    fn a_memory_kill_that_did_not_end_the_run_changes_nothing() {
        let clean = judged(0, Some(scope(0, 1)), Some(0));
        assert!(clean.ending.is_none() && clean.error.is_none());
        // The CLI failed by itself, after one of its builds was killed.
        let own = judged(1, Some(scope(1, 1)), Some(1));
        assert_eq!(
            own.ending.unwrap(),
            json!({"kind":"crashed","exit":1,"why":"no successful model result"})
        );
    }

    #[test]
    fn a_kill_without_evidence_of_host_memory_is_an_ordinary_crash() {
        let watchdog = cap::Outcome {
            method: Some(cap::Method::Rlimit),
            ..scope(137, 1)
        };
        let local = cap::Outcome {
            local_oom: Some(true),
            ..scope(137, 1)
        };
        for cap in [scope(137, 0), watchdog, local] {
            assert_eq!(
                judged(137, Some(cap), None).ending.unwrap(),
                json!({"kind":"crashed","why":"missing adaptor result"})
            );
        }
        assert_eq!(
            judged(1, Some(scope(1, 0)), Some(137)).ending.unwrap(),
            json!({"kind":"crashed","exit":137,"why":"no successful model result"})
        );
        let limit = cap::Outcome {
            memory_limit: true,
            local_oom: Some(true),
            ..scope(137, 1)
        };
        assert_eq!(
            judged(137, Some(limit), None).ending.unwrap(),
            json!({"kind":"limit","limit":"memory"})
        );
    }
}
