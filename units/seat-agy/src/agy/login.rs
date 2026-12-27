//! Sign the one native login in remotely with `agy login --no-browser`.
//! The bounds, pasted-code flow and child cleanup follow seat-claude.
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader, Lines, Take,
};

use super::child::Cli;
use super::{Config, auth};
use hgl_ai_kit::adaptor::binding::account_ok;
use hgl_ai_kit::adaptor::unattended;

/// The default most time a sign-in may take, from the start of the CLI.
pub const TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The sign-in deadline from `cfg.login_timeout()`.
pub fn deadline(cfg: &Config) -> tokio::time::Sleep {
    tokio::time::sleep(cfg.login_timeout())
}

/// The most of the CLI's output read for the address, in lines and in all.
const MAX_LINES: usize = 200;
const MAX_OUTPUT: u64 = 1 << 20;

static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://[^\s<>\x22'\x00-\x1f\x7f-\u{009f}]+").expect("the address pattern")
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

// Discard buffered prompt text and the search limit. Read remaining bytes
// without decoding or accumulating lines, even while awaiting a pasted code.
async fn drain<R: AsyncRead + Unpin>(lines: Output<R>) -> Result<(), Failed> {
    let mut stream = lines.into_inner().into_inner().into_inner();
    tokio::io::copy(&mut stream, &mut tokio::io::sink())
        .await
        .map_err(|e| local(format!("reading login output: {e}")))?;
    Ok(())
}

type Output<R> = Lines<BufReader<Take<R>>>;

/// The HTTPS address in the prompt, which may be on either stream.
async fn address_in(
    output: &mut Output<impl AsyncRead + Unpin>,
    diagnostic: &mut Output<impl AsyncRead + Unpin>,
) -> Result<Option<String>, Failed> {
    let (mut out_open, mut err_open) = (true, true);
    for _ in 0..MAX_LINES {
        let line = tokio::select! {
            line = output.next_line(), if out_open => {
                out_open = matches!(line, Ok(Some(_)));
                line
            },
            line = diagnostic.next_line(), if err_open => {
                err_open = matches!(line, Ok(Some(_)));
                line
            },
            else => break,
        };
        if output.get_ref().get_ref().limit() == 0 || diagnostic.get_ref().get_ref().limit() == 0 {
            return Err(failed("refused", "login prompt exceeded the output limit"));
        }
        if let Some(line) = line.map_err(|_| failed("refused", "invalid login output"))?
            && let Some(m) = ADDRESS.find(&line)
        {
            return Ok(Some(m.as_str().to_owned()));
        }
    }
    Ok(None)
}

/// Sign `account` in. `out` gets the `code` line; `pasted` is the person's code (one
/// line, `None` at the end of input), read off the runtime's thread so that the sign-in
/// can give up while the person is away. `give_up` ends it: `cfg.login_timeout()`
/// (default [`TIMEOUT`]) after the start for the program, an event for a test. The CLI
/// is then killed and reaped, and its exit ends the sign-in with whatever it left running
/// (#2804).
pub async fn login(
    cfg: &Config,
    account: &str,
    by: &str,
    give_up: impl std::future::Future<Output = ()>,
    mut out: impl FnMut(&Value),
    pasted: impl std::future::Future<Output = Option<String>>,
) -> Result<Value, Failed> {
    if by != "pasted" || cfg.account.as_deref() != Some(account) {
        return Err(failed(
            "not-available",
            "select the configured native account and a pasted code",
        ));
    }
    cfg.logins
        .placeable(account)
        .map_err(|e| local(e.to_string()))?;
    let dir = cfg.home.join(auth::NATIVE);
    for path in [cfg.home.join(".gemini"), dir.clone()] {
        if path.is_symlink() {
            return Err(local("unsafe native login directory"));
        }
        hgl_ai_kit::adaptor::login::private_dir(&path).map_err(|e| local(e.to_string()))?;
    }
    if !auth::safe_login(&dir) {
        return Err(local("unsafe native login"));
    }
    let mut cmd = unattended::command(
        &cfg.program,
        &cfg.env,
        &[("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")],
    )
    .map_err(|e| local(format!("cannot prepare the CLI: {e}")))?;
    cmd.current_dir(&cfg.home)
        .args(["login", "--no-browser"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut cli = Cli::spawn(cmd, cfg.cleanup()).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            failed("not-available", "the CLI is not installed")
        } else {
            local(format!("could not start the CLI: {e}"))
        }
    })?;
    let mut stdin = cli.child.stdin.take();
    let stdout = cli.child.stdout.take();
    let stderr = cli.child.stderr.take();
    let waiting = |e| local(format!("waiting for the CLI: {e}"));
    let flow = async {
        let stdout = stdout.ok_or_else(|| failed("refused", "no output"))?;
        let stderr = stderr.ok_or_else(|| failed("refused", "no diagnostic stream"))?;
        // Sign-in prompts may go to either stream. Forward only the HTTPS address.
        let mut output = BufReader::new(stdout.take(MAX_OUTPUT)).lines();
        let mut diagnostic = BufReader::new(stderr.take(MAX_OUTPUT)).lines();
        let address = {
            let search = address_in(&mut output, &mut diagnostic);
            tokio::pin!(search);
            tokio::select! {
                found = &mut search => found?,
                // It may have shown the address just before its exit.
                status = cli.wait() => {
                    status.map_err(waiting)?;
                    tokio::time::timeout(cfg.cleanup().drain, search).await.unwrap_or(Ok(None))?
                }
            }
        };
        let address = address.ok_or_else(|| failed("refused", "the CLI showed no address"))?;
        out(&json!({"line": "code", "address": address}));
        let sent = std::cell::Cell::new(false);
        let submit = async {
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
            sent.set(true);
            Ok(())
        };
        let talk = async { tokio::try_join!(submit, drain(output), drain(diagnostic)) };
        // The exit ends it: no person is waited for, nor a helper that holds a pipe.
        tokio::select! {
            biased;
            exited = cli.exited() => exited,
            told = talk => {
                told?;
                cli.exited().await
            }
        }
        .map_err(waiting)?;
        if !sent.get() {
            // An old token must not pass for this sign-in.
            return Err(failed("refused", "the CLI ended before it had the code"));
        }
        Ok::<_, Failed>(address)
    };
    let done = tokio::select! {
        r = flow => Some(r),
        () = give_up => None,
    };
    let shown = match done {
        Some(Ok(address)) => address,
        // A sign-in that failed or was given up takes its CLI with it.
        failure => {
            cli.kill().await;
            return Err(match failure {
                Some(Err(e)) => e,
                _ => failed("timed-out", "the sign-in was not done in time"),
            });
        }
    };
    let status = cli.wait().await.map_err(waiting)?;
    if !status.success()
        || !auth::safe_login(&dir)
        || !matches!(auth::active(cfg).await, Ok(Some(_)))
    {
        return Err(failed("refused", "the CLI did not sign the login in"));
    }
    Ok(json!({"account": account, "signed_in": true, "code": shown}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_is_an_account_and_a_way() {
        assert_eq!(
            request(&json!({"account": "agy-a", "by": "pasted"})).unwrap(),
            ("agy-a", "pasted")
        );
        assert!(request(&json!({"account": "../x", "by": "pasted"})).is_err());
        assert!(request(&json!({"account": "agy-a", "by": "email"})).is_err());
        assert!(request(&json!({"by": "pasted"})).is_err());
    }

    #[test]
    fn the_address_is_the_first_https_link() {
        let line = "Browser didn't open? Use the url below to sign in: https://login.example/oauth/authorize?code=true&state=x \n";
        assert_eq!(
            ADDRESS.find(line).unwrap().as_str(),
            "https://login.example/oauth/authorize?code=true&state=x"
        );
    }

    /// #2815: ANSI escape sequences and other control characters terminate the URL.
    #[test]
    fn the_address_excludes_ansi_and_control_characters() {
        let expected = "https://login.example/oauth/authorize?code=true&state=x";
        for line in [
            format!("\x1b[36m{expected}\x1b[0m\n"),
            format!("\x1b]8;;{expected}\x07Sign in\x1b]8;;\x07\n"),
            format!("{expected}\x7ftrailing"),
            format!("{expected}\u{009b}0m"),
        ] {
            let found = ADDRESS.find(&line).unwrap().as_str();
            assert_eq!(found, expected, "{line:?}");
        }
    }
}
