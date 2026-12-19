//! Launch the binding the bridge selected. Cap's own records are on
//! stderr. Stdout and stdin belong to the adaptor.
use crate::{
    Env,
    endpoint::{ENDPOINT_ENV, Endpoint, TOKEN_ENV},
    job::Job,
    note_send::TurnHandler,
    redact::single_line,
    soft_limit,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    process::Command,
    sync::mpsc,
};

fn file(value: &Value) -> Result<tempfile::NamedTempFile> {
    let f = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(&f, value)?;
    Ok(f)
}

fn command(env: &Env, name: &str) -> Result<Command> {
    let path = env
        .get(OsStr::new("PATH"))
        .context("missing command path")?;
    let mut cmd = Command::new(name);
    cmd.env_clear().env("PATH", path).kill_on_drop(true);
    // Do not pass a bridge's hub or forge credentials to a model.
    for key in ["HOME", "USER", "LANG", "LC_ALL", "TMPDIR", "TERM", "SHELL"] {
        if let Some(v) = env.get(OsStr::new(key)) {
            cmd.env(key, v);
        }
    }
    Ok(cmd)
}

pub async fn request(env: &Env, program: &str, words: &[&str], request: &Value) -> Result<Value> {
    let req = file(request)?;
    let out = command(env, program)?
        .args(words)
        .arg("--request")
        .arg(req.path())
        .arg("--json")
        .stdin(Stdio::null())
        .output()
        .await
        .with_context(|| format!("running {program}"))?;
    let value: Value = serde_json::from_slice(&out.stdout).context("bad command response")?;
    if !out.status.success() {
        if value["code"] == "in-use" {
            bail!("in-use");
        }
        bail!(
            "{}",
            single_line(value["error"].as_str().unwrap_or("command failed"), 512)
        );
    }
    Ok(value)
}

fn path(value: &Value) -> Result<PathBuf> {
    let dir = value["dir"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("missing directory")?;
    Ok(std::path::absolute(dir)?)
}

pub fn task_dir(value: &Value) -> Result<PathBuf> {
    path(value)
}

fn cap(env: &Env, j: &Job, cwd: &Path, session: &Path, binding: &Path) -> Result<Command> {
    let b = &j.binding;
    let mut cmd = command(env, "hgl-ai")?;
    cmd.args([
        "cap",
        "96G",
        "--time",
        &soft_limit::HARD_SECS.to_string(),
        "--soft-time",
        "90m",
        "--profile",
        "implementor",
        "--writable",
    ])
    .arg(cwd)
    .arg("--writable")
    .arg(session)
    .args([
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
    if let Some(resume) = &b.session {
        cmd.args(["--resume", resume]);
    }
    cmd.arg("--capture");
    Ok(cmd)
}

#[derive(Default)]
pub struct Run {
    pub launched: bool,
    pub result: Value,
    pub capture: Option<crate::record::Capture>,
    pub usage: Value,
    pub session: Option<String>,
    pub ending: Option<Value>,
    pub error: Option<String>,
    pub quota: bool,
}

impl Run {
    fn observe(&mut self, line: Value) -> Result<()> {
        ensure!(self.result.is_null(), "line after adaptor result");
        if let Some(id) = line["session_id"].as_str().filter(|s| !s.is_empty()) {
            self.session = Some(id.into());
        }
        for key in ["input_tokens", "output_tokens"] {
            if let Some(n) = line[key].as_u64() {
                self.usage[key] = json!(n);
            }
        }
        self.quota |= line["quota"] == true;
        match line["line"].as_str() {
            Some("result") => self.result = line,
            Some("started" | "usage" | "limit") => {}
            _ => bail!("invalid adaptor line"),
        }
        Ok(())
    }
    fn complete(&mut self, status: Option<i32>, cap: Value) -> Result<()> {
        let r = &self.result;
        let code = status.context("cap killed")?;
        ensure!(cap["status"] == code, "missing or mismatched cap status");
        for limit in ["memory", "time"] {
            if cap[format!("{limit}_limit")] == true {
                self.ending = Some(json!({"kind":"limit","limit":limit}));
                bail!("{limit} limit reached");
            }
        }
        ensure!(
            cap["stopped"] == false
                && cap["command_status"] == code
                && cap["memory_limit"] == false
                && cap["time_limit"] == false,
            "cap stopped or inconsistent"
        );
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
        ensure!(!self.quota, "allowance spent");
        ensure!(r["refused"] != true, "model refused the turn");
        ensure!(
            code == 0
                && r["result_ok"] == true
                && r["ended"]["kind"] == "exited"
                && r["ended"]["status"] == 0
                && self.session.is_some(),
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

// Keep draining after an overlong line. A full pipe must never prevent
// the child from exiting or hide its final record.
async fn lines(
    stream: impl AsyncRead + Unpin,
    mut take: impl FnMut(Value) -> Result<()>,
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
            if !oversized
                && let Ok(v) = serde_json::from_slice(&buf)
                && let Err(e) = take(v)
            {
                error = Err(e);
            }
            oversized = false;
            buf.clear();
        }
        reader.consume(n);
    }
    if !oversized && let Ok(v) = serde_json::from_slice(&buf) {
        take(v)?;
    }
    error
}

pub async fn launch(
    env: &Env,
    handler: &TurnHandler<'_>,
    dir: &Path,
    prompt: String,
    out: &mut dyn Write,
    run: &mut Run,
) -> Result<()> {
    let j = handler.job;
    let copy = j.copy();
    let where_ = request(
        env,
        &format!("seat-{}", j.binding.runtime),
        &["where"],
        &json!({"account":j.binding.account,"binding":copy}),
    )
    .await?;
    let session = path(&where_)?;
    let binding = file(&copy)?;
    let cwd = &handler.trees.checkout;
    let mut cmd = cap(env, j, cwd, &session, binding.path())?;
    let endpoint = Endpoint::bind().await?;
    cmd.env("HGL_AI_SEAT", j.serves())
        .env("HGL_AI_ROLE", "implementor")
        .env("HGL_AI_TASK_DIR", dir)
        .env("HGL_AI_TURN", &j.turn_id)
        .env(
            "HGL_AI_NOTE_KIND",
            j.items()[0].note["env"]["kind"].as_str().unwrap(),
        )
        .env(ENDPOINT_ENV, endpoint.address())
        .env(TOKEN_ENV, endpoint.token())
        .env("HGL_AI_NOTE_ROUTES_READY", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn().context("launching capped adaptor")?;
    run.launched = true;
    let pid = child.id().unwrap() as i32;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut cap_result = Value::Null;
    let (tx, limits) = mpsc::channel(8);
    let turn = async {
        let write = async move { stdin.write_all(prompt.as_bytes()).await };
        let seat = lines(stdout, |v| run.observe(v));
        let cap = lines(stderr, |v| {
            if v["cap"] == "soft" {
                let _ = tx.try_send(format!("soft {} limit {} passed", v["limit"], v["soft"]));
            } else if v["cap"] == "result" {
                ensure!(cap_result.is_null(), "duplicate cap result");
                cap_result = v;
            }
            Ok(())
        });
        tokio::join!(child.wait(), write, seat, cap)
    };
    let stop = || {
        // Cap and the command are a new process group. Cap owns reaping
        // and escalation. Do not return and start git until the run exits.
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
    };
    let ((status, written, seat, cap), end) = tokio::select! {
        done=soft_limit::beside(turn,j,soft_limit::input(),limits,out,stop)=>done,
        err=endpoint.serve(handler)=>{stop();child.wait().await?;err?;bail!("listener stopped");}
    };
    if let Some(reason) = end {
        run.ending = Some(json!({"kind":"controller-ended","reason":reason}));
        bail!("controller ended: {reason}");
    }
    seat?;
    cap?;
    run.capture = crate::record::capture(&session, &run.result);
    run.complete(status?.code(), cap_result)?;
    written?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn an_oversized_line_is_skipped_and_the_next_line_is_parsed() {
        let s = format!(
            "{}\n{{\"line\":\"usage\",\"input_tokens\":8}}\n",
            "x".repeat(1 << 20)
        );
        let mut run = Run::default();
        lines(s.as_bytes(), |v| run.observe(v)).await.unwrap();
        assert_eq!(run.usage["input_tokens"], 8);
    }
    #[test]
    fn a_stop_at_the_time_limit_is_not_success() {
        let mut run = Run::default();
        assert!(
            run.complete(Some(143), json!({"status":143,"time_limit":true}))
                .is_err()
        );
        assert_eq!(run.ending.unwrap()["limit"], "time");
    }
}
