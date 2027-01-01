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

use std::cell::RefCell;
use std::ops::Range;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader, Lines, Take,
};

use super::child::Cli;
use super::renewal::{Staged, signed_in};
use super::{Config, VARIABLE, auth, keychain};
use hgl_ai_kit::adaptor::binding::account_ok;
use hgl_ai_kit::redact::Masked;

/// The default most time a sign-in may take, from the start of the CLI.
pub const TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The sign-in deadline from `cfg.login_timeout()`.
pub fn deadline(cfg: &Config) -> tokio::time::Sleep {
    tokio::time::sleep(cfg.login_timeout())
}

/// The most of the CLI's output read for the address, in lines and in all.
const MAX_LINES: usize = 200;
const MAX_OUTPUT: u64 = 1 << 20;

static ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://[^\s<>\x22'\p{Cc}]+").expect("the address pattern"));

/// The most of the CLI's stderr that is kept, in bytes. For a moment it can be twice that.
const MAX_TAIL: usize = 16 * 1024;
/// The most of its last line that is passed on, in characters.
const MAX_SAID: usize = 200;

/// Terminal sequences, and any other control character.
static CONTROL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?|\p{Cc}")
        .expect("the control pattern")
});
/// An address of the web, also without its scheme, or of a person, and a word as long as a
/// token.
static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\S*(?:://|@|\?\S*=|[A-Za-z0-9-]\.[A-Za-z]{2,}(?::[0-9]+|/))\S*",
        r"|[A-Za-z0-9_+/=.~%#-]{24,}",
    ))
    .expect("the private pattern")
});

/// The end of what the CLI says on stderr.
#[derive(Default)]
struct Tail {
    bytes: Vec<u8>,
    /// Its first line has lost its start.
    cut: bool,
}

impl Tail {
    /// Read `stderr` to its end. It can be cancelled and called again, also after the end.
    async fn follow(&mut self, stderr: &mut (impl AsyncRead + Unpin)) {
        while matches!(stderr.read_buf(&mut self.bytes).await, Ok(n) if n > 0) {
            if self.bytes.len() > 2 * MAX_TAIL {
                self.bytes.drain(..self.bytes.len() - MAX_TAIL);
                self.cut = true;
            }
        }
    }

    /// The last line, for a person to read: without an address, one of `codes`, or what
    /// could be a credential (hgl-ai#6561). A line that lost its start is not given, since
    /// the name that shows a credential can be gone.
    fn last_line(&self, codes: &[String]) -> Option<String> {
        let text = String::from_utf8_lossy(&self.bytes);
        let lines: Vec<_> = text
            .split(['\n', '\r'])
            .skip(usize::from(self.cut))
            .map(|line| CONTROL.replace_all(line, ""))
            .collect();
        let text = lines.join("\n");
        let line = text.lines().map(str::trim).rfind(|line| !line.is_empty())?;
        let start = line.as_ptr().addr() - text.as_ptr().addr();
        // Each is looked for in the text as it was: what one hides can be a part of another.
        let private = PRIVATE.find_iter(line).map(|m| m.range());
        let hidden = private
            .chain(places(line, codes))
            .map(|m| start + m.start..start + m.end);
        let line = Masked::new(&text, hidden).excerpt(start..start + line.len());
        Some(
            String::from_utf8_lossy(&line)
                .chars()
                .take(MAX_SAID)
                .collect(),
        )
    }
}

/// Where `line` has one of `codes` or a part of one, however short: a pasted code is
/// `code#state`, or the address that holds both, and the CLI may name either. A place is
/// given once, with the longest that starts there, so there are no more than characters.
fn places(line: &str, codes: &[String]) -> Vec<Range<usize>> {
    let mut parts: Vec<&str> = codes
        .iter()
        .flat_map(|code| std::iter::once(code.as_str()).chain(code.split(['#', '?', '&', '='])))
        .filter(|part| !part.is_empty())
        .collect();
    parts.sort_unstable_by_key(|part| (std::cmp::Reverse(part.len()), *part));
    parts.dedup();
    line.char_indices()
        .filter_map(|(at, _)| {
            let longest = parts.iter().find(|part| line[at..].starts_with(**part))?;
            Some(at..at + longest.len())
        })
        .collect()
}

/// `failed`, with the CLI's own reason where it gave one.
fn with_reason(mut failed: Failed, said: &Tail, codes: &[String]) -> Failed {
    if failed.code.is_some()
        && let Some(line) = said.last_line(codes)
    {
        failed.error = format!("{}; the CLI said: {line}", failed.error);
    }
    failed
}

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

type Output<R> = Lines<BufReader<Take<R>>>;

async fn read_prompt<R: AsyncRead + Unpin>(
    lines: &mut Output<R>,
) -> (Option<String>, Option<String>) {
    let mut address = None;
    let mut device_code = None;
    for _ in 0..MAX_LINES {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if let Some(code) = line.strip_prefix("Device code: ").filter(|s| !s.is_empty()) {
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
    (address, device_code)
}

async fn drain_prompt(
    search: impl std::future::Future<Output = (Option<String>, Option<String>)>,
    wait: Duration,
) -> (Option<String>, Option<String>) {
    tokio::time::timeout(wait, search)
        .await
        .unwrap_or((None, None))
}

async fn drain<R: AsyncRead + Unpin>(lines: Output<R>) -> Result<(), Failed> {
    let mut stream = lines.into_inner().into_inner().into_inner();
    tokio::io::copy(&mut stream, &mut tokio::io::sink())
        .await
        .map_err(|e| local(format!("reading login output: {e}")))?;
    Ok(())
}

fn show_prompt(
    by: &str,
    address: Option<String>,
    device_code: Option<String>,
    exited: bool,
    mut out: impl FnMut(&Value),
) -> Result<String, Failed> {
    let address = address.ok_or_else(|| failed("refused", "the CLI showed no address"))?;
    if by == "device" {
        let code = device_code.ok_or_else(|| failed("not-available", "no device code"))?;
        out(&json!({"line": "code", "address": address, "code": code}));
        Ok(code)
    } else if exited {
        Err(failed("refused", "the CLI ended before it had the code"))
    } else {
        out(&json!({"line": "code", "address": address}));
        Ok(address)
    }
}

/// Sign `account` in. `out` gets the `code` line; `pasted` is the person's code (one
/// line, `None` at the end of input), read off the runtime's thread so that the sign-in
/// can give up while the person is away. `give_up` ends it: `cfg.login_timeout()`
/// (default [`TIMEOUT`]) after the start for the program, an event for a test. The CLI
/// is then killed and reaped, and its exit ends the sign-in with whatever it left running.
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
            "a login directory of its own needs Linux or macOS on this adaptor",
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
    // The codes of this sign-in, which no error may repeat.
    let codes = RefCell::new(Vec::<String>::new());
    let cleanup = cfg.cleanup();
    let mut cmd = keychain::command(&cfg.program, &cfg.env, None)
        .map_err(|e| local(format!("cannot prepare the CLI: {e}")))?;
    cmd.env(VARIABLE, staged.dir())
        .args(["auth", "login"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut cli = Cli::spawn(cmd, cleanup).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            failed("not-available", "the CLI is not installed")
        } else {
            local(format!("could not start the CLI: {e}"))
        }
    })?;
    let mut stdin = cli.child.stdin.take();
    let stdout = cli.child.stdout.take();
    let mut stderr = cli.child.stderr.take().expect("piped");
    let mut said = Tail::default();
    let waiting = |e| local(format!("waiting for the CLI: {e}"));
    let flow = async {
        let stdout = stdout.ok_or_else(|| failed("refused", "no output"))?;
        let mut lines = BufReader::new(stdout.take(MAX_OUTPUT)).lines();
        let mut exited_status = None;
        let (address, device_code) = {
            let search = read_prompt(&mut lines);
            tokio::pin!(search);
            tokio::select! {
                found = &mut search => found,
                // It may have shown the address just before its exit.
                status = cli.wait() => {
                    exited_status = Some(status.map_err(waiting)?);
                    drain_prompt(search, cleanup.drain).await
                }
            }
        };
        let exited = exited_status.is_some();
        let shown = show_prompt(by, address, device_code, exited, &mut out)?;
        if by == "device" {
            codes.borrow_mut().push(shown.clone());
            drop(stdin.take());
        }
        if let Some(status) = exited_status {
            return Ok::<_, Failed>((status.success(), shown));
        }
        let sent = std::cell::Cell::new(by == "device");
        let submit = async {
            if by == "device" {
                return Ok(());
            }
            let code = pasted
                .await
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
                .ok_or_else(|| failed("refused", "no code was pasted"))?;
            codes.borrow_mut().push(code.clone());
            if let Some(mut w) = stdin.take() {
                w.write_all(format!("{code}\n").as_bytes())
                    .await
                    .map_err(|e| failed("refused", format!("giving the CLI the code: {e}")))?;
                drop(w);
            }
            sent.set(true);
            Ok(())
        };
        let talk = async { tokio::try_join!(submit, drain(lines)) };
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
            return Err(failed("refused", "the CLI ended before it had the code"));
        }
        let status = cli.wait().await.map_err(waiting)?;
        Ok::<_, Failed>((status.success(), shown))
    };
    let done = {
        let work = async {
            tokio::select! {
                r = flow => Some(r),
                () = give_up => None,
            }
        };
        tokio::pin!(work);
        // The CLI never waits for its stderr to be read. That may end before the CLI does.
        tokio::select! {
            done = &mut work => done,
            () = said.follow(&mut stderr) => work.await,
        }
    };
    let (ok, shown) = match done {
        Some(Ok(ok)) => ok,
        // A sign-in that failed or was given up takes its CLI with it.
        failure => {
            cli.kill().await;
            let _ = tokio::time::timeout(cleanup.drain, said.follow(&mut stderr)).await;
            let failure = match failure {
                Some(Err(e)) => e,
                _ => failed("timed-out", "the sign-in was not done in time"),
            };
            return Err(with_reason(failure, &said, &codes.borrow()));
        }
    };
    if !ok || !auth::present(staged.dir()) {
        // What it said just before its exit is still in the pipe.
        let _ = tokio::time::timeout(cleanup.drain, said.follow(&mut stderr)).await;
        let failure = failed("refused", "the CLI did not sign the login in");
        return Err(with_reason(failure, &said, &codes.borrow()));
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

    fn last_line(said: &str, codes: &[&str]) -> Option<String> {
        let said = Tail {
            bytes: said.into(),
            cut: false,
        };
        let codes: Vec<_> = codes.iter().map(|code| (*code).to_owned()).collect();
        said.last_line(&codes)
    }

    /// hgl-ai#6561: the person sees why the CLI failed, and no address, code or token.
    #[test]
    fn the_last_line_is_passed_on_without_an_address_or_a_code() {
        let line = |said: &str| last_line(said, &["abcd1234#state567"]);
        assert_eq!(
            line("a warning\n\x1b[31mCouldn't save your login\x1b[0m\r\n\n").unwrap(),
            "Couldn't save your login"
        );
        for (said, want) in [
            ("code abcd1234#state567 is bad", "code [redacted] is bad"),
            ("code 'abcd1234' is bad", "code '[redacted]' is bad"),
            ("state state567 is bad", "state [redacted] is bad"),
            (
                "open https://claude.ai/x?code=true now",
                "open [redacted] now",
            ),
            ("open claude.ai/x?code=1 now", "open [redacted] now"),
            ("open claude.ai/oauth now", "open [redacted] now"),
            (
                "no answer of api.example.com:443 yet",
                "no answer of [redacted] yet",
            ),
            ("someone@example.com has no plan", "[redacted] has no plan"),
        ] {
            assert_eq!(line(said).unwrap(), want);
        }
        let token = "x1-".repeat(12);
        assert_eq!(line(&format!("token {token}")).unwrap(), "token [redacted]");
        assert_eq!(line(&"no ".repeat(400)).unwrap().chars().count(), MAX_SAID);
        assert_eq!(line(" \n\x1b[0m\n"), None);
    }

    #[test]
    fn a_short_code_and_each_part_of_one_are_hidden() {
        for (code, said, want) in [
            ("123", "invalid code 123", "invalid code [redacted]"),
            // What the code is a part of stays hidden, and so does what is a part of it.
            (":", "open https://local.test", "open [redacted]"),
            (
                "t",
                "write to me@local.test",
                "wri[redacted]e [redacted]o [redacted]",
            ),
            (
                "//local",
                "open https://local.test now",
                "open [redacted] now",
            ),
            ("aba", "bad ababa", "bad [redacted]"),
            ("a1#z", "invalid a1, z", "invalid [redacted], [redacted]"),
            (
                "https://x.example/cb?code=q7&state=s9",
                "bad q7",
                "bad [redacted]",
            ),
        ] {
            assert_eq!(last_line(said, &[code]).unwrap(), want);
        }
    }

    #[test]
    fn a_place_of_a_code_is_given_once_and_with_the_longest_part() {
        let many = ["a#".repeat(2_000)];
        assert_eq!(places(&"a".repeat(1_000), &many).len(), 1_000);
        let codes = ["ab#abc#bcd".to_owned()];
        assert_eq!(places("xabcd", &codes), [1..4, 2..5]);
    }

    /// The kit's rule finds a credential by its name, also a short one.
    #[test]
    fn a_short_credential_with_a_name_is_hidden() {
        for said in [
            "refused: Authorization: Bearer q7w8",
            "refused: access_token=q7w8",
        ] {
            let line = last_line(said, &[]).unwrap();
            assert!(
                line.starts_with("refused") && !line.contains("q7w8"),
                "{line}"
            );
        }
    }

    #[tokio::test]
    async fn the_last_line_outlasts_any_amount_before_it() {
        let mut said = Tail::default();
        let noise = "a warning\n".repeat(60_000);
        said.follow(&mut format!("{noise}Couldn't save your login\n").as_bytes())
            .await;
        assert!(said.bytes.len() <= 2 * MAX_TAIL);
        assert_eq!(said.last_line(&[]).unwrap(), "Couldn't save your login");
        // A second call goes on where the first ended, and a line without its start is none.
        let mut said = Tail::default();
        said.follow(&mut "Bearer ".as_bytes()).await;
        said.follow(&mut "ab ".repeat(20_000).as_bytes()).await;
        assert_eq!(said.last_line(&[]), None);
        said.follow(&mut "\nthe end".as_bytes()).await;
        assert_eq!(said.last_line(&[]).unwrap(), "the end");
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

    #[test]
    fn exited_pasted_login_publishes_no_address() {
        let url = "https://claude.ai/oauth/authorize?code=true&state=x";
        let mut lines = Vec::new();
        let err = show_prompt("pasted", Some(url.into()), None, true, |v| {
            lines.push(v.clone());
        })
        .unwrap_err();
        assert_eq!(err.code, Some("refused"));
        assert!(err.error.contains("before it had the code"), "{err:?}");
        assert!(lines.is_empty());

        let shown = show_prompt("pasted", Some(url.into()), None, false, |v| {
            lines.push(v.clone());
        })
        .unwrap();
        assert_eq!(shown, url);
        assert_eq!(lines, [json!({"line": "code", "address": url})]);

        lines.clear();
        let code = Some("ABCD-EFGH".into());
        let shown = show_prompt("device", Some(url.into()), code, true, |v| {
            lines.push(v.clone());
        })
        .unwrap();
        assert_eq!(shown, "ABCD-EFGH");
        assert_eq!(
            lines,
            [json!({"line": "code", "address": url, "code": "ABCD-EFGH"})]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn drain_prompt_honors_drain_timeout_and_reads_buffered_prompt() {
        let url = "https://login.example/device";

        // A configured wait longer than the 2s default keeps reading across a virtual gap
        // and returns the prompt once controlled input arrives.
        let (mut writer, reader) = tokio::io::duplex(128);
        let mut lines = BufReader::new(reader.take(MAX_OUTPUT)).lines();
        let waiting = drain_prompt(read_prompt(&mut lines), Duration::from_secs(6));
        tokio::pin!(waiting);
        writer.write_all(b"Device code: ABCD-EFGH\n").await.unwrap();
        tokio::select! {
            biased;
            got = &mut waiting => panic!("drain_prompt ended before URL: {got:?}"),
            () = tokio::time::advance(Duration::from_secs(3)) => {}
        }
        let line = format!("{url}\n");
        writer.write_all(line.as_bytes()).await.unwrap();
        drop(writer);
        let got = waiting.await;
        assert_eq!(got, (Some(url.into()), Some("ABCD-EFGH".into())));

        // A buffered prompt already in the pipe finishes without advancing virtual time.
        let (mut writer, reader) = tokio::io::duplex(128);
        let prompt = format!("Device code: ABCD-EFGH\n{url}\n");
        writer.write_all(prompt.as_bytes()).await.unwrap();
        let mut lines = BufReader::new(reader.take(MAX_OUTPUT)).lines();
        let waiting = drain_prompt(read_prompt(&mut lines), Duration::from_secs(6));
        tokio::pin!(waiting);
        let got = tokio::select! {
            biased;
            got = &mut waiting => got,
            () = std::future::ready(()) => panic!("buffered prompt did not finish"),
        };
        assert_eq!(got, (Some(url.into()), Some("ABCD-EFGH".into())));

        // An open stream with no address finishes once virtual time passes the configured wait.
        let (_writer, reader) = tokio::io::duplex(64);
        let mut lines = BufReader::new(reader.take(MAX_OUTPUT)).lines();
        let waiting = drain_prompt(read_prompt(&mut lines), Duration::from_secs(1));
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            got = &mut waiting => panic!("drain_prompt ended while open: {got:?}"),
            () = std::future::ready(()) => {}
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(waiting.await, (None, None));
    }
}
