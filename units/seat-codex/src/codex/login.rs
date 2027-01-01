//! Codex device sign-in. v2 printed the remote command. Here the kit
//! forwards its device challenge while the CLI waits for the browser.
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

use super::child::Cli;
use super::{Config, VARIABLE, auth};
use hgl_ai_kit::adaptor::binding::account_ok;
use hgl_ai_kit::adaptor::{proc, unattended};

/// The default most time a sign-in may take, from the start of the CLI.
pub const TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The sign-in deadline from `cfg.login_timeout()`.
pub fn deadline(cfg: &Config) -> tokio::time::Sleep {
    tokio::time::sleep(cfg.login_timeout())
}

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
    let cleanup = cfg.cleanup();
    let mut cmd = unattended::command(&cfg.program, &cfg.env, super::UNATTENDED)
        .map_err(|e| local(format!("cannot prepare the CLI: {e}")))?;
    let marker = format!("seat-codex-login-{}", uuid::Uuid::new_v4());
    cmd.env(VARIABLE, fresh.path())
        .env(proc::MARKER, &marker)
        .args(["login", "-c", super::FILE_STORE, "--device-auth"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut cli = Cli::spawn_marked(cmd, marker, cleanup).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            failed("not-available", "the CLI is not installed")
        } else {
            local(format!("could not start the CLI: {e}"))
        }
    })?;
    let stdout = cli.child.stdout.take().unwrap();
    let stderr = cli.child.stderr.take().unwrap();
    let waiting = |e| local(format!("waiting for the CLI: {e}"));
    let mut shown = None;
    let flow = async {
        let mut read = Box::pin(read_challenge(stdout, stderr, &mut out, &mut shown));
        let status = tokio::select! {
            r = &mut read => {
                r?;
                cli.wait().await.map_err(waiting)?
            }
            status = cli.wait() => {
                let status = status.map_err(waiting)?;
                if let Ok(r) = tokio::time::timeout(cleanup.drain, &mut read).await {
                    r?;
                }
                status
            }
        };
        Ok::<_, Failed>(status.success())
    };
    let done = tokio::select! {
        r = flow => Some(r),
        () = give_up => None,
    };
    let ok = match done {
        Some(Ok(ok)) => ok,
        failure => {
            cli.kill().await;
            return Err(match failure {
                Some(Err(e)) => e,
                _ => failed("timed-out", "the sign-in was not done in time"),
            });
        }
    };
    let shown = shown.ok_or_else(|| failed("refused", "the CLI showed no device challenge"))?;
    let bytes = if ok {
        match auth::read(&fresh.path().join(auth::FILE)) {
            Ok(bytes) if auth::has_token(&bytes) => Some(bytes),
            Ok(_) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(local(format!("reading auth.json: {e}"))),
        }
    } else {
        None
    };
    let Some(bytes) = bytes else {
        return Err(failed("refused", "the CLI did not sign the login in"));
    };
    auth::install(&dir, &bytes).map_err(|e| local(format!("installing auth.json: {e}")))?;
    Ok(json!({"account": account, "signed_in": true, "code": shown}))
}

async fn read_challenge(
    stdout: impl tokio::io::AsyncRead + Unpin,
    stderr: impl tokio::io::AsyncRead + Unpin,
    out: &mut impl FnMut(&Value),
    shown: &mut Option<String>,
) -> Result<(), Failed> {
    let mut stdout = BufReader::new(stdout.take(MAX_OUTPUT)).lines();
    let mut stderr = BufReader::new(stderr.take(MAX_OUTPUT)).lines();
    // Never pair a diagnostic on one stream with a challenge on the other.
    let mut on_stdout = Challenge::default();
    let mut on_stderr = Challenge::default();
    let (mut end_out, mut end_err) = (false, false);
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
            *shown = Some(code.to_owned());
        }
    }
    if !end_out || !end_err {
        return Err(failed("refused", "too much sign-in output"));
    }
    if shown.is_none() {
        return Err(failed("refused", "the CLI showed no device challenge"));
    }
    Ok(())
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

    #[tokio::test]
    async fn closed_streams_without_a_challenge_fail_immediately() {
        let (out_w, out_r) = tokio::io::duplex(64);
        let (err_w, err_r) = tokio::io::duplex(64);
        drop((out_w, err_w));
        let mut lines = Vec::new();
        let mut shown = None;
        let res = read_challenge(out_r, err_r, &mut |v| lines.push(v.clone()), &mut shown).await;
        let err = res.unwrap_err();
        assert_eq!(err.code, Some("refused"));
        assert_eq!(err.error, "the CLI showed no device challenge");
        assert!(lines.is_empty());
        assert!(shown.is_none());
    }
}
