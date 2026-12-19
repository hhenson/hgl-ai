//! `login` (cmd.seat.login.v1): sign an account's login directory in from afar. Written
//! new: v2 printed the commands of `login::sign_in` for a person to run in a terminal;
//! here the adaptor runs `claude auth login` itself, under the login's directory, shows
//! the address it prints as the `code` line, and gives it the code that the person
//! pastes back (one line of stdin). Claude Code has no device code: `by: device` is not
//! available.
//!
//! How the real CLI behaves without a terminal is #2450's to probe; the stand-in of
//! the integration tier prints an address, reads a code and saves a login.

use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::{Config, VARIABLE, auth};
use crate::shared::binding::account_ok;

/// The most time a sign-in may take, from the start of the CLI.
pub const TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// The most of the CLI's output read for the address.
const MAX_LINES: usize = 200;

static ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://[^\s<>\x22']+").expect("the address pattern"));

/// A refused login, with the contract's code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    pub code: &'static str,
    pub error: String,
}

fn failed(code: &'static str, error: impl Into<String>) -> Failed {
    Failed {
        code,
        error: error.into(),
    }
}

/// The request: `{account, by}`; `Err` is a usage error.
pub fn request(v: &Value) -> Result<(String, String), String> {
    let account = v["account"]
        .as_str()
        .filter(|a| account_ok(a))
        .ok_or("the request names no account")?;
    let by = v["by"]
        .as_str()
        .filter(|b| matches!(*b, "device" | "pasted"))
        .ok_or("the request's `by` is not device or pasted")?;
    Ok((account.into(), by.into()))
}

/// Sign `account` in. `out` gets the `code` line; `pasted` reads the person's code (one
/// line, `None` at the end of input).
pub async fn login(
    cfg: &Config,
    account: &str,
    by: &str,
    timeout: Duration,
    mut out: impl FnMut(&Value),
    pasted: impl FnOnce() -> Option<String> + Send + 'static,
) -> Result<Value, Failed> {
    if !super::LOGIN_DIR {
        return Err(failed(
            "not-available",
            "a login directory of its own needs Linux on this adaptor",
        ));
    }
    if by != "pasted" {
        return Err(failed(
            "not-available",
            "Claude Code signs in by a pasted code, not a device code",
        ));
    }
    let dir = cfg
        .logins
        .create(account)
        .map_err(|e| failed("refused", format!("the login's directory: {e}")))?;
    cfg.logins
        .checked(account)
        .map_err(|e| failed("refused", e.to_string()))?;
    let base = crate::shared::unattended::command(&cfg.program)
        .map_err(|e| failed("refused", format!("cannot prepare the CLI: {e}")))?;
    let mut cmd = tokio::process::Command::from(base);
    for key in std::env::vars_os().map(|(k, _)| k) {
        if !crate::shared::proc::allows(&key) {
            cmd.env_remove(key);
        }
    }
    cmd.env(VARIABLE, &dir)
        .args(["auth", "login"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| {
        let why = if e.kind() == std::io::ErrorKind::NotFound {
            "the CLI is not installed".to_string()
        } else {
            format!("could not start the CLI: {e}")
        };
        failed("not-available", why)
    })?;
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let flow = async {
        let mut lines =
            BufReader::new(stdout.ok_or_else(|| failed("refused", "no output"))?).lines();
        let mut address = None;
        for _ in 0..MAX_LINES {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    if let Some(m) = ADDRESS.find(&line) {
                        address = Some(m.as_str().to_string());
                        break;
                    }
                }
                _ => break,
            }
        }
        let address = address.ok_or_else(|| failed("refused", "the CLI showed no address"))?;
        out(&json!({"line": "code", "address": address}));
        let code = tokio::task::spawn_blocking(pasted)
            .await
            .ok()
            .flatten()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .ok_or_else(|| failed("refused", "no code was pasted"))?;
        if let Some(mut w) = stdin.take() {
            w.write_all(format!("{code}\n").as_bytes())
                .await
                .map_err(|e| failed("refused", format!("giving the CLI the code: {e}")))?;
            drop(w);
        }
        // Read on, so that the CLI is never stopped by a full pipe.
        while let Ok(Some(_)) = lines.next_line().await {}
        let status = child
            .wait()
            .await
            .map_err(|e| failed("refused", format!("waiting for the CLI: {e}")))?;
        Ok::<_, Failed>((status.success(), address))
    };
    let (ok, address) = match tokio::time::timeout(timeout, flow).await {
        Ok(r) => r?,
        Err(_) => return Err(failed("timed-out", "the sign-in was not done in time")),
    };
    if !ok || !auth::present(&dir) {
        return Err(failed("refused", "the CLI did not sign the login in"));
    }
    Ok(json!({"account": account, "signed_in": true, "code": address}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_is_an_account_and_a_way() {
        assert_eq!(
            request(&json!({"account": "claude-a", "by": "pasted"})).unwrap(),
            ("claude-a".to_string(), "pasted".to_string())
        );
        assert!(request(&json!({"account": "../x", "by": "pasted"})).is_err());
        assert!(request(&json!({"account": "claude-a", "by": "email"})).is_err());
        assert!(request(&json!({"by": "pasted"})).is_err());
    }

    #[test]
    fn the_address_is_the_first_https_link() {
        let line = "Browser didn't open? Use the url below to sign in: https://claude.ai/oauth/authorize?code=true&state=x \n";
        assert_eq!(
            ADDRESS.find(line).unwrap().as_str(),
            "https://claude.ai/oauth/authorize?code=true&state=x"
        );
    }

    #[tokio::test]
    async fn a_device_code_is_not_available() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config::resolve(&super::super::Settings {
            logins: Some(d.path().to_string_lossy().into_owned()),
            program: Some("/nonexistent/claude".into()),
            ..Default::default()
        })
        .unwrap();
        let mut lines = Vec::new();
        let err = login(
            &cfg,
            "claude-a",
            "device",
            TIMEOUT,
            |v| lines.push(v.clone()),
            || None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "not-available");
        assert!(lines.is_empty());
    }
}
