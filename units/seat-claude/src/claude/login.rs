//! `login` (cmd.seat.login.v1): sign an account's login directory in from afar. Written
//! new: v2 printed the commands of `login::sign_in` for a person to run in a terminal;
//! here the adaptor runs `claude auth login` itself, in a directory apart under the
//! login's (hgl-ai#4670: a renewal must not replace what it writes), shows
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
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

use super::renewal::{Staged, signed_in};
use super::{Config, VARIABLE, auth};
use hgl_ai_kit::adaptor::binding::account_ok;
use hgl_ai_kit::adaptor::{proc, unattended};

/// The most time a sign-in may take, from the start of the CLI.
pub const TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// The most of the CLI's output read for the address, in lines and in all.
const MAX_LINES: usize = 200;
const MAX_OUTPUT: u64 = 1 << 20;

static ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://[^\s<>\x22'\p{Cc}]+").expect("the address pattern"));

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

/// Sign `account` in. `out` gets the `code` line; `pasted` is the person's code (one
/// line, `None` at the end of input), read off the runtime's thread so that the sign-in
/// can give up while the person is away. `give_up` ends it: [`TIMEOUT`] after the start
/// for the program, an event for a test. The CLI is then killed and reaped.
pub async fn login(
    cfg: &Config,
    account: &str,
    by: &str,
    give_up: impl std::future::Future<Output = ()>,
    mut out: impl FnMut(&Value),
    pasted: impl std::future::Future<Output = Option<String>>,
) -> Result<Value, Failed> {
    if !cfg.login_dir {
        return Err(failed(
            "not-available",
            "a login directory of its own needs Linux on this adaptor",
        ));
    }
    if by != "pasted" && !cfg.device {
        return Err(failed(
            "not-available",
            "Claude Code signs in by a pasted code, not a device code",
        ));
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
    let staged =
        Staged::new(&dir).map_err(|e| local(format!("the directory of the sign-in: {e}")))?;
    let base = unattended::command(&cfg.program, &cfg.env, super::UNATTENDED)
        .map_err(|e| local(format!("cannot prepare the CLI: {e}")))?;
    let mut cmd = tokio::process::Command::from(base);
    cmd.env(VARIABLE, staged.dir())
        .args(["auth", "login"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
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
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let flow = async {
        let stdout = stdout.ok_or_else(|| failed("refused", "no output"))?;
        let mut lines = BufReader::new(stdout.take(MAX_OUTPUT)).lines();
        let mut address = None;
        let mut device_code = None;
        for _ in 0..MAX_LINES {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    if let Some(code) = line.strip_prefix("Device code: ").filter(|s| !s.is_empty())
                    {
                        device_code = Some(code.to_owned());
                    }
                    if let Some(m) = ADDRESS.find(&line) {
                        address = Some(m.as_str().to_string());
                        break;
                    }
                }
                _ => break,
            }
        }
        let address = address.ok_or_else(|| failed("refused", "the CLI showed no address"))?;
        let shown = if by == "device" {
            let code = device_code.ok_or_else(|| failed("not-available", "no device code"))?;
            out(&json!({"line": "code", "address": address, "code": code}));
            drop(stdin.take());
            code
        } else {
            out(&json!({"line": "code", "address": address}));
            let code = pasted
                .await
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
                .ok_or_else(|| failed("refused", "no code was pasted"))?;
            if let Some(mut w) = stdin.take() {
                w.write_all(format!("{code}\n").as_bytes())
                    .await
                    .map_err(|e| failed("refused", format!("giving the CLI the code: {e}")))?;
                drop(w);
            }

            address
        };
        // Read on, so that the CLI is never stopped by a full pipe.
        while let Ok(Some(_)) = lines.next_line().await {}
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
        // And what is left of its group is gone before the login answers (v2's reap).
        if group.is_some() {
            let tree = proc::TreeId {
                marker: None,
                pgid: group,
            };
            let grace = cfg.limits.kill_grace;
            proc::reap(&tree, Duration::ZERO, grace).await;
        }
    }
    let (ok, shown) = match done {
        Some(r) => r?,
        None => return Err(failed("timed-out", "the sign-in was not done in time")),
    };
    if !ok || !auth::present(staged.dir()) {
        return Err(failed("refused", "the CLI did not sign the login in"));
    }
    // The running workers of the account go on under the new sign-in.
    signed_in(&dir, &staged)
        .map_err(|e| local(format!("keeping the new sign-in, so sign in again: {e}")))?;
    Ok(json!({"account": account, "signed_in": true, "code": shown}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_is_an_account_and_a_way() {
        assert_eq!(
            request(&json!({"account": "claude-a", "by": "pasted"})).unwrap(),
            ("claude-a", "pasted")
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

    #[test]
    fn the_address_stops_before_ansi_and_control_characters() {
        let url = "https://claude.ai/oauth/authorize?code=true&state=x";
        for line in [
            format!("Open {url}\x1b[0m\n"),
            format!("\x1b[36m{url}\x1b[0m"),
            format!("\x1b]8;;{url}\x07Sign in\x1b]8;;\x07"),
            format!("\x1b]8;;{url}\x1b\\Sign in\x1b]8;;\x1b\\"),
            format!("{url}\u{9b}0m"),
            format!("{url}\x7f"),
        ] {
            assert_eq!(ADDRESS.find(&line).unwrap().as_str(), url, "{line:?}");
        }
        assert!(ADDRESS.find("https://\x1b[0m").is_none());
    }

    #[tokio::test]
    async fn a_device_code_is_not_available() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config::resolve(
            &super::super::Settings {
                logins: Some(d.path().to_string_lossy().into_owned()),
                program: Some("/nonexistent/claude".into()),
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap();
        let mut lines = Vec::new();
        let err = login(
            &cfg,
            "claude-a",
            "device",
            std::future::pending(),
            |v| lines.push(v.clone()),
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, Some("not-available"));
        assert!(lines.is_empty());
    }

    /// Review r26 5: a login whose place is the CLI's own directory (not there yet) is
    /// refused before anything is made, and with no code of the contract.
    #[tokio::test]
    async fn a_login_in_the_native_directory_is_refused_before_anything_is_made() {
        if !super::super::LOGIN_DIR {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let native = d.path().join(".claude");
        let mut cfg = Config::resolve(
            &super::super::Settings {
                logins: Some(native.join("logins").to_string_lossy().into_owned()),
                program: Some("/nonexistent/claude".into()),
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap();
        cfg.logins.native = Some(native.clone());
        let err = login(
            &cfg,
            "claude-a",
            "pasted",
            std::future::pending(),
            |_| {},
            async { None },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, None, "{err:?}");
        assert!(err.error.contains("separate"), "{err:?}");
        assert!(!native.exists());
    }
}
