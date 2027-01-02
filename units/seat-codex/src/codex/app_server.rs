//! The login's current limits from `codex app-server` over stdio: no model turn, and
//! nothing is written under the login's `sessions/` (#3019).
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout};

use super::{Config, UNIT, VARIABLE};
use hgl_ai_kit::adaptor::child::Cli;
use hgl_ai_kit::adaptor::unattended;

/// The most time for an answer, under `usage_timeout`: install ends a whole `usage`
/// after 60 s, and the fallback has to come before that.
const LIMIT: Duration = Duration::from_secs(30);
/// The most of the server's output read.
const MAX_OUTPUT: u64 = 1 << 20;

/// The result of `account/rateLimits/read` under the login at `home`. A reason never
/// holds the CLI's own text, which can name addresses and accounts.
pub(super) async fn rate_limits(cfg: &Config, home: &Path) -> Result<Value, String> {
    let cleanup = cfg.cleanup();
    let mut cmd = unattended::command(&cfg.program, &cfg.env, super::UNATTENDED)
        .map_err(|e| format!("cannot prepare the CLI: {e}"))?;
    // It refuses a run's third flag, `--ignore-user-config` (codex-cli 0.177.4).
    cmd.arg("app-server")
        .args(super::command::NO_APPS)
        .args(["-c", super::FILE_STORE])
        .env(VARIABLE, home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut cli = Cli::spawn(cmd, cleanup).map_err(|e| format!("could not start the CLI: {e}"))?;
    let stdin = cli.child.stdin.take().expect("piped");
    let stdout = cli.child.stdout.take().expect("piped");
    // Boxed, so that a call given up closes the server's input with it.
    let mut asked = Box::pin(ask(stdin, stdout));
    let answer = tokio::time::timeout(cfg.usage_timeout().min(LIMIT), async {
        tokio::select! {
            biased;
            answer = &mut asked => Some(answer),
            _ = cli.exited() => None,
        }
    })
    .await;
    let answer = match answer {
        Ok(Some(answer)) => answer,
        // It ended first: what it wrote is still in the pipe.
        Ok(None) => {
            let _ = cli.wait().await;
            drain_answer(cleanup.drain, &mut asked).await
        }
        Err(_) => Err("the CLI gave no limits in time".into()),
    };
    drop(asked);
    // The server ends with its input. One that does not is killed.
    let ended = tokio::time::timeout(cfg.limits.kill_grace, cli.exited()).await;
    if matches!(ended, Ok(Ok(()))) {
        let _ = cli.wait().await;
    } else {
        cli.kill().await;
    }
    answer
}

async fn ask(mut to: ChildStdin, from: ChildStdout) -> Result<Value, String> {
    let mut lines = BufReader::new(from.take(MAX_OUTPUT)).lines();
    let client = json!({"name": UNIT, "version": env!("CARGO_PKG_VERSION")});
    let hello = json!({"id": 1, "method": "initialize", "params": {"clientInfo": client}});
    send(&mut to, &hello).await?;
    reply(&mut lines, 1).await?;
    send(&mut to, &json!({"method": "initialized"})).await?;
    let read = json!({
        "id": 2,
        "method": "account/rateLimits/read",
        "params": {"excludeResetCreditDetails": true},
    });
    send(&mut to, &read).await?;
    reply(&mut lines, 2).await
}

async fn send(to: &mut ChildStdin, message: &Value) -> Result<(), String> {
    to.write_all(format!("{message}\n").as_bytes())
        .await
        .map_err(|e| format!("asking the CLI: {e}"))
}

/// The result of request `id`, past the server's own requests and notifications.
async fn reply(
    lines: &mut Lines<BufReader<tokio::io::Take<ChildStdout>>>,
    id: u64,
) -> Result<Value, String> {
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|e| format!("reading the CLI's answer: {e}"))?
    {
        let Ok(mut v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v["id"] != id || v.get("method").is_some() {
            continue;
        }
        return match v.get_mut("result") {
            Some(result) => Ok(result.take()),
            None => Err(format!(
                "the CLI could not read the limits (code {})",
                v["error"]["code"].as_i64().unwrap_or_default()
            )),
        };
    }
    Err("the CLI ended without an answer".into())
}

async fn drain_answer<F>(wait: Duration, asked: F) -> Result<Value, String>
where
    F: std::future::Future<Output = Result<Value, String>>,
{
    tokio::time::timeout(wait, asked)
        .await
        .unwrap_or_else(|_| Err("the CLI ended without an answer".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn drain_answer_waits_for_the_configured_drain_timeout() {
        let before = tokio::time::Instant::now();
        let res = drain_answer(Duration::from_secs(4), std::future::pending()).await;
        let after = tokio::time::Instant::now();
        assert_eq!(res.unwrap_err(), "the CLI ended without an answer");
        assert_eq!(after.duration_since(before), Duration::from_secs(4));

        let before = tokio::time::Instant::now();
        let res = drain_answer(Duration::from_secs(4), async { Ok(json!({"ok": true})) }).await;
        let after = tokio::time::Instant::now();
        assert_eq!(res.unwrap(), json!({"ok": true}));
        assert_eq!(after.duration_since(before), Duration::ZERO);
    }
}
