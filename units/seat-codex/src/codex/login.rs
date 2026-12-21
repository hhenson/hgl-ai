//! Codex device sign-in. v2 printed the remote command. Here the kit
//! forwards its device challenge while the CLI waits for the browser.
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

use super::{Config, VARIABLE, auth};
use hgl_ai_kit::adaptor::binding::account_ok;
use hgl_ai_kit::adaptor::{proc, unattended};

/// The most time a sign-in may take, from the start of the CLI.
pub const TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// The most of the CLI's output read for the address, in lines and in all.
const MAX_LINES: usize = 200;
const MAX_OUTPUT: u64 = 1 << 20;

/// A refused login, with the contract's code where one says it; a failure of this
/// host's settings or files has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    pub code: Option<&'static str>,
    pub error: String,
}

fn failed(code: &'static str, error: impl Into<String>) -> Failed {
    Failed {
        code: Some(code),
        error: error.into(),
    }
}

fn local(error: impl Into<String>) -> Failed {
    Failed {
        code: None,
        error: error.into(),
    }
}

/// The request: `{account, by}`; `Err` is a usage error.
pub fn request(v: &Value) -> Result<(&str, &str), String> {
    let account = v["account"]
        .as_str()
        .filter(|a| account_ok(a))
        .ok_or("the request names no account")?;
    let by = v["by"]
        .as_str()
        .filter(|b| matches!(*b, "device" | "pasted"))
        .ok_or("the request's `by` is not device or pasted")?;
    Ok((account, by))
}

// The CLI prints a styled URL and a one-time code, in either order.
static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
static HOST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[a-zA-Z0-9-]+\.)+[a-zA-Z]+$").unwrap());
static DEVICE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z0-9]{4,6}-[A-Z0-9]{4,6}$").unwrap());

#[derive(Default)]
struct Challenge {
    address: Option<String>,
    code: Option<String>,
    awaiting_code: bool,
}

impl Challenge {
    fn line(&mut self, text: &str) -> Option<(&str, &str)> {
        let text = ANSI.replace_all(text, "");
        let line = text.trim();
        if line.is_empty() {
            return None;
        }
        // Only the next nonempty line of the CLI's code prompt is a candidate.
        // Diagnostics on this same stream can have exactly the code's shape.
        let prompted = self.awaiting_code;
        self.awaiting_code = line.starts_with("2. Enter this one-time code");
        if let Some((host, path)) = line
            .strip_prefix("https://")
            .and_then(|s| s.split_once('/'))
            && HOST.is_match(host)
            && matches!(path, "codex/device" | "codex/device/")
        {
            self.address = Some(line.to_owned());
        } else if prompted && DEVICE.is_match(line) {
            self.code = Some(line.to_owned());
        }
        self.address.as_deref().zip(self.code.as_deref())
    }
}

pub async fn login(
    cfg: &Config,
    account: &str,
    by: &str,
    give_up: impl std::future::Future<Output = ()>,
    mut out: impl FnMut(&Value),
) -> Result<Value, Failed> {
    if by != "device" {
        return Err(failed("not-available", "Codex requires a device code"));
    }
    // The place is checked before anything is made of it.
    cfg.logins
        .placeable(account)
        .map_err(|e| local(e.to_string()))?;
    cfg.logins
        .create(account)
        .map_err(|e| local(format!("the login's directory: {e}")))?;
    let dir = cfg
        .logins
        .checked(account)
        .map_err(|e| local(e.to_string()))?;
    if dir.join("auth.json").is_symlink() {
        return Err(local("unexpected login link"));
    }
    // A previous file must neither satisfy this challenge nor be lost on refusal.
    let fresh = tempfile::Builder::new()
        .prefix(".device-")
        .tempdir_in(&dir)
        .map_err(|e| local(format!("preparing sign-in: {e}")))?;
    let base = unattended::command(&cfg.program, &cfg.env, super::UNATTENDED)
        .map_err(|e| local(format!("cannot prepare the CLI: {e}")))?;
    let mut cmd = tokio::process::Command::from(base);
    let marker = format!("seat-codex-login-{}", uuid::Uuid::new_v4());
    cmd.env(VARIABLE, fresh.path())
        .env(proc::MARKER, &marker)
        .args(["login", "-c", super::FILE_STORE, "--device-auth"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            failed("not-available", "the CLI is not installed")
        } else {
            local(format!("could not start the CLI: {e}"))
        }
    })?;
    // The CLI leads its own session (`unattended::command`), so its group is its id.
    let group = child
        .id()
        .and_then(|p| i32::try_from(p).ok())
        .filter(|g| *g > 1);
    let flow = async {
        let mut stdout = BufReader::new(child.stdout.take().unwrap().take(MAX_OUTPUT)).lines();
        let mut stderr = BufReader::new(child.stderr.take().unwrap().take(MAX_OUTPUT)).lines();
        // Never pair a diagnostic on one stream with a challenge on the other.
        let mut on_stdout = Challenge::default();
        let mut on_stderr = Challenge::default();
        let (mut end_out, mut end_err) = (false, false);
        let mut shown = None;
        for _ in 0..MAX_LINES {
            let (stream, line) = tokio::select! {
                line = stdout.next_line(), if !end_out => match line {
                    Ok(Some(l)) => (&mut on_stdout, l),
                    _ => { end_out = true; continue; }
                },
                line = stderr.next_line(), if !end_err => match line {
                    Ok(Some(l)) => (&mut on_stderr, l),
                    _ => { end_err = true; continue; }
                },
                else => break,
            };
            if shown.is_some() {
                continue;
            }
            if let Some((address, code)) = stream.line(&line) {
                out(&json!({"line":"code","address":address,"code":code}));
                shown = Some(code.to_owned());
            }
        }
        if !end_out || !end_err {
            return Err(failed("refused", "too much sign-in output"));
        }
        let shown = shown.ok_or_else(|| failed("refused", "the CLI showed no device challenge"))?;
        let status = child
            .wait()
            .await
            .map_err(|e| local(format!("waiting for the CLI: {e}")))?;
        Ok::<_, Failed>((status.success(), shown))
    };
    let done = tokio::select! {
        r = flow => Some(r),
        () = give_up => None,
    };
    if !matches!(done, Some(Ok(_))) {
        // A sign-in that failed or was given up takes its CLI with it: its group killed
        // while the CLI is not yet waited for (so the group is still its own), then the
        // CLI waited for.
        if let Some(g) = group {
            // SAFETY: killpg(2) only sends a signal.
            unsafe { libc::killpg(g, libc::SIGKILL) };
        }
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    // Even a normally exited CLI can leave a helper with its pipes closed.
    let tree = proc::TreeId {
        marker: Some(marker),
        pgid: group,
    };
    proc::reap(&tree, Duration::ZERO, cfg.limits.kill_grace).await;
    let (ok, shown) = match done {
        Some(r) => r?,
        None => return Err(failed("timed-out", "the sign-in was not done in time")),
    };
    if !ok || !auth::present(fresh.path()).map_err(|e| local(format!("reading auth.json: {e}")))? {
        return Err(failed("refused", "the CLI did not sign the login in"));
    }
    std::fs::rename(fresh.path().join("auth.json"), dir.join("auth.json"))
        .map_err(|e| local(format!("installing auth.json: {e}")))?;
    Ok(json!({"account": account, "signed_in": true, "code": shown}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_prompted_code_completes_the_device_challenge() {
        let address = "https://login.example/codex/device";
        let prompt = "2. Enter this one-time code (expires in 15 minutes)";
        for lines in [
            ["INFO-1234", address, "WARN-5678", prompt, "ABCD-EFGH"],
            ["INFO-1234", prompt, "ABCD-EFGH", "WARN-5678", address],
        ] {
            let mut challenge = Challenge::default();
            for line in &lines[..4] {
                assert_eq!(challenge.line(line), None, "{line}");
            }
            assert_eq!(challenge.line(lines[4]), Some((address, "ABCD-EFGH")));
        }
        let mut interrupted = Challenge::default();
        for line in [address, prompt, "diagnostic", "INFO-1234"] {
            assert_eq!(interrupted.line(line), None);
        }
    }

    #[test]
    fn the_request_is_an_account_and_a_way() {
        assert_eq!(
            request(&json!({"account": "codex-a", "by": "pasted"})).unwrap(),
            ("codex-a", "pasted")
        );
        assert!(request(&json!({"account": "../x", "by": "pasted"})).is_err());
        assert!(request(&json!({"account": "codex-a", "by": "email"})).is_err());
        assert!(request(&json!({"by": "pasted"})).is_err());
    }

    #[tokio::test]
    async fn a_pasted_code_is_not_available() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config::resolve(
            &super::super::Settings {
                logins: Some(d.path().to_string_lossy().into_owned()),
                program: Some("/nonexistent/codex".into()),
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap();
        let mut lines = Vec::new();
        let err = login(&cfg, "codex-a", "pasted", std::future::pending(), |v| {
            lines.push(v.clone())
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, Some("not-available"));
        assert!(lines.is_empty());
    }

    /// Review r26 5: a login whose place is the CLI's own directory (not there yet) is
    /// refused before anything is made, and with no code of the contract.
    #[tokio::test]
    async fn a_login_in_the_native_directory_is_refused_before_anything_is_made() {
        let d = tempfile::tempdir().unwrap();
        let native = d.path().join(".codex");
        let mut cfg = Config::resolve(
            &super::super::Settings {
                logins: Some(native.join("logins").to_string_lossy().into_owned()),
                program: Some("/nonexistent/codex".into()),
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap();
        cfg.logins.native = Some(native.clone());
        let err = login(&cfg, "codex-a", "device", std::future::pending(), |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, None, "{err:?}");
        assert!(err.error.contains("separate"), "{err:?}");
        assert!(!native.exists());
    }
}
