//! Sign the one native Kimi login in remotely with `kimi login` (device code).
//! The CLI runs in a home of its own with no sign-in ([`renewal::Staged`]): with one it
//! would renew that and ask nobody, so a login could not be signed in anew. Bounds, challenge parsing
//! and process-group cleanup follow seat-codex and seat-agy (#2804, #2815).

use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader};

use super::child::Cli;
use super::{Config, KIMI_CODE_HOME, UNATTENDED, auth, renewal};
use hgl_ai_kit::adaptor::binding::account_ok;
use hgl_ai_kit::adaptor::unattended;

/// The default most time a sign-in may take, from the start of the CLI.
pub const TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The sign-in deadline from `cfg.login_timeout()`.
pub fn deadline(cfg: &Config) -> tokio::time::Sleep {
    tokio::time::sleep(cfg.login_timeout())
}

/// The most of the CLI's output read for the challenge, in lines and in all.
const MAX_LINES: usize = 200;
const MAX_OUTPUT: u64 = 1 << 20;

static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap()
});
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://[^\s<>\x22'\x00-\x1f\x7f-\u{009f}]+").expect("the address pattern")
});
static DEVICE_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Z0-9]{4,8}-[A-Z0-9]{4,8}\b").expect("device code pattern"));
static QUERY_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:[?&]user_code=)([A-Za-z0-9_-]{4,32})").expect("query code pattern")
});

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

#[derive(Default)]
struct Challenge {
    address: Option<String>,
    code: Option<String>,
    awaiting_code: bool,
}

impl Challenge {
    fn line(&mut self, text: &str) -> Option<(&str, &str)> {
        let stripped = ANSI.replace_all(text, "");
        let line = stripped.trim();
        if line.is_empty() {
            return None;
        }
        let prompted = self.awaiting_code;
        let lower = line.to_ascii_lowercase();
        self.awaiting_code = lower.contains("code");
        if let Some(m) = ADDRESS.find(line) {
            let url = m.as_str();
            self.address = Some(url.to_owned());
            if self.code.is_none()
                && let Some(cap) = QUERY_CODE.captures(url)
            {
                self.code = Some(cap[1].to_owned());
            }
        }
        if self.code.is_none()
            && (prompted
                || lower.contains("code")
                || DEVICE_CODE.find(line).is_some_and(|m| m.as_str() == line))
            && let Some(m) = DEVICE_CODE.find(line)
        {
            self.code = Some(m.as_str().to_owned());
        }
        self.address.as_deref().zip(self.code.as_deref())
    }
}

/// Sign `account` in via Kimi's device flow. `out` gets the `code` line while the
/// CLI polls for completion. `give_up` ends the wait, killing and reaping the CLI
/// group (#2804).
pub async fn login(
    cfg: &Config,
    account: &str,
    by: &str,
    give_up: impl std::future::Future<Output = ()>,
    mut out: impl FnMut(&Value),
) -> Result<Value, Failed> {
    if by != "device" || cfg.account.as_deref() != Some(account) {
        return Err(failed(
            "not-available",
            "select the configured native account and a device code",
        ));
    }
    let login = match cfg.logins.checked(account) {
        Err(hgl_ai_kit::adaptor::login::LoginError::Missing(_)) => cfg
            .logins
            .create(account)
            .map_err(|e| e.to_string())
            .and_then(|_| cfg.logins.checked(account).map_err(|e| e.to_string())),
        login => login.map_err(|e| e.to_string()),
    }
    .map_err(local)?;
    let dir = cfg.home.join(auth::NATIVE);
    let creds = dir.join(auth::CREDENTIALS_DIR);
    for path in [&dir, &creds] {
        if path.is_symlink() {
            return Err(local("unsafe native login directory"));
        }
        hgl_ai_kit::adaptor::login::private_dir(path).map_err(|e| local(e.to_string()))?;
    }
    if !auth::safe_login(&dir) {
        return Err(local("unsafe native login"));
    }
    let staged = renewal::Staged::new(cfg, &login)
        .map_err(|e| local(format!("the directory of the sign-in: {e}")))?;
    let cleanup = cfg.cleanup();
    let cmd =
        command(cfg, staged.dir()).map_err(|e| local(format!("cannot prepare the CLI: {e}")))?;
    let mut cli = Cli::spawn(cmd, cleanup).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            failed("not-available", "the CLI is not installed")
        } else {
            local(format!("could not start the CLI: {e}"))
        }
    })?;
    let stdout = cli.child.stdout.take().expect("piped");
    let stderr = cli.child.stderr.take().expect("piped");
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
    let signed_in = ok
        && renewal::signed_in(cfg, &login, &staged)
            .await
            .map_err(|e| local(format!("saving the new sign-in: {e}")))?;
    if !signed_in {
        return Err(failed("refused", "the CLI did not sign the login in"));
    }
    Ok(json!({"account": account, "signed_in": true, "code": shown}))
}

/// `kimi login` in the CLI's home `home`.
fn command(cfg: &Config, home: &std::path::Path) -> std::io::Result<std::process::Command> {
    let mut cmd = unattended::command(&cfg.program, &cfg.env, UNATTENDED)?;
    cmd.current_dir(home)
        .env(KIMI_CODE_HOME, home)
        .arg("login")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(cmd)
}

/// Have the CLI renew the sign-in in `home`. What came of it is in the files there. Once it
/// shows a code for a person the vendor has refused, and the CLI is ended.
pub(super) async fn renew(cfg: &Config, home: &std::path::Path) -> Result<(), String> {
    let cmd = command(cfg, home).map_err(|e| format!("cannot prepare the CLI: {e}"))?;
    let mut cli =
        Cli::spawn(cmd, cfg.cleanup()).map_err(|e| format!("could not start the CLI: {e}"))?;
    let stdout = cli.child.stdout.take().expect("piped");
    let stderr = cli.child.stderr.take().expect("piped");
    let done = {
        let asked = tokio::sync::Notify::new();
        let mut shown = None;
        let mut show = |_: &Value| asked.notify_one();
        let mut read = std::pin::pin!(read_challenge(stdout, stderr, &mut show, &mut shown));
        let exited = async {
            tokio::select! {
                // Without a code its output just ends, which is no fault here.
                _ = &mut read => cli.exited().await,
                exited = cli.exited() => exited,
            }
        };
        tokio::select! {
            exited = exited => exited.map_err(|e| format!("waiting for the CLI: {e}")),
            () = asked.notified() => Err("the CLI asked for a new sign-in".into()),
            () = tokio::time::sleep(cfg.usage_timeout()) => Err("the CLI timed out".into()),
        }
    };
    if done.is_err() {
        cli.kill().await;
        return done;
    }
    match cli.wait().await {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err("the CLI failed".into()),
        Err(e) => Err(format!("waiting for the CLI: {e}")),
    }
}

async fn read_challenge(
    stdout: impl AsyncRead + Unpin,
    stderr: impl AsyncRead + Unpin,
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
            out(&json!({"line": "code", "address": address, "code": code}));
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
    fn the_request_is_an_account_and_a_way() {
        assert_eq!(
            request(&json!({"account": "kimi-a", "by": "device"})).unwrap(),
            ("kimi-a", "device")
        );
        assert!(request(&json!({"account": "../x", "by": "device"})).is_err());
        assert!(request(&json!({"account": "kimi-a", "by": "email"})).is_err());
        assert!(request(&json!({"by": "device"})).is_err());
    }

    #[test]
    fn device_challenge_extracts_url_and_code_without_control_characters() {
        let mut c = Challenge::default();
        assert_eq!(
            c.line("Open \x1b[36mhttps://login.example/device\x1b[0m"),
            None
        );
        assert_eq!(
            c.line("Enter code: ABCD-EFGH"),
            Some(("https://login.example/device", "ABCD-EFGH"))
        );

        let mut q = Challenge::default();
        assert_eq!(
            q.line(
                "\x1b]8;;https://login.example/device?user_code=WXYZ-1234\x07Sign in\x1b]8;;\x07"
            ),
            None
        );
        let mut q2 = Challenge::default();
        assert_eq!(
            q2.line("Visit https://login.example/device?user_code=WXYZ-1234\x7f"),
            Some((
                "https://login.example/device?user_code=WXYZ-1234",
                "WXYZ-1234"
            ))
        );
    }

    #[tokio::test]
    async fn a_pasted_code_is_not_available() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let cfg = Config::resolve(
            &super::super::Settings {
                account: Some("kimi-a".into()),
                logins: Some(home.join("logins").to_string_lossy().into_owned()),
                program: Some("/nonexistent/kimi".into()),
                ..Default::default()
            },
            &hgl_ai_kit::command::Ctx {
                env: [("HOME".into(), home.into())].into(),
                ..Default::default()
            },
        )
        .unwrap();
        let mut lines = Vec::new();
        let err = login(&cfg, "kimi-a", "pasted", std::future::pending(), |v| {
            lines.push(v.clone())
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, Some("not-available"));
        assert!(lines.is_empty());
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
