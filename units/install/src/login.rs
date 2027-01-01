use crate::{
    client::{Host, Limits, Login, Role, Settings},
    files, logins,
    sys::{Cmd, Output, RealSystem, System},
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{adaptor::binding::account_ok, redact};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

fn valid_user(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && !s.starts_with('-')
        && s != "root"
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
        && s.bytes().any(|b| b.is_ascii_lowercase())
}

pub(crate) fn adaptor(host: &Host, settings: &Settings, user: &str, runtime: &str) -> Result<Cmd> {
    ensure!(
        valid_user(user) && account_ok(runtime),
        "invalid user or runtime"
    );
    if user == settings.user {
        return host.command(settings, &format!("seat-{runtime}"));
    }
    Ok(Cmd::new("/usr/bin/sudo")
        .args([
            "-n",
            "-H",
            "-u",
            user,
            "--",
            "/usr/local/libexec/hgl-v3-seat",
            runtime,
        ])
        .bounded_output(1 << 20))
}

/// Ask the adaptor `cmd` a question that may run the vendor's CLI.
pub(crate) fn ask(
    system: &impl System,
    cmd: &Cmd,
    limits: Limits,
    args: &[&str],
) -> Result<Output> {
    let seconds = limits.adaptor_seconds;
    let out = system.run(
        &cmd.clone()
            .args(args.iter().copied())
            .time_limit(Some(Duration::from_secs(seconds.into()))),
    )?;
    ensure!(
        !out.timed_out,
        "adaptor ran out of time after {seconds} s (limits.adaptor_seconds)"
    );
    Ok(out)
}

fn late(limit: Duration) -> anyhow::Error {
    anyhow::anyhow!(
        "adaptor did not end its login within {} s (limits.command_seconds)",
        limit.as_secs()
    )
}

/// Whether `fd` has more to read, or its end, before `end`.
fn readable(fd: RawFd, end: Instant) -> io::Result<bool> {
    loop {
        let left = end.saturating_duration_since(Instant::now()).as_millis();
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let left = libc::c_int::try_from(left).unwrap_or(libc::c_int::MAX);
        // SAFETY: one initialized pollfd entry with a live descriptor.
        let ready = unsafe { libc::poll(&mut poll, 1, left) };
        if ready >= 0 {
            return Ok(ready > 0);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// The end of one step of an adaptor that has nothing more to wait for.
trait Deadline {
    /// Whether `fd` has more to read, or its end, before this has passed.
    fn readable(&mut self, fd: RawFd) -> io::Result<bool>;
    fn passed(&mut self) -> bool;
    fn late(&self) -> anyhow::Error;
}

struct Until {
    limit: Duration,
    end: Instant,
}

impl Until {
    /// `limit` from now.
    fn after(limit: Duration) -> Self {
        let end = Instant::now() + limit;
        Self { limit, end }
    }
}

impl Deadline for Until {
    fn readable(&mut self, fd: RawFd) -> io::Result<bool> {
        readable(fd, self.end)
    }
    fn passed(&mut self) -> bool {
        Instant::now() >= self.end
    }
    fn late(&self) -> anyhow::Error {
        late(self.limit)
    }
}

/// The wait for more output of the adaptor, which ends at `deadline`.
fn within<R: AsRawFd>(mut deadline: impl Deadline) -> impl FnMut(&R) -> Result<()> {
    move |output| {
        ensure!(deadline.readable(output.as_raw_fd())?, deadline.late());
        Ok(())
    }
}

/// The adaptor's next line, `None` at the end of its output. `wait` comes before each
/// read, so one with a limit also ends a line that does not go on.
fn line<R: Read>(
    reader: &mut BufReader<R>,
    mut wait: impl FnMut(&R) -> Result<()>,
) -> Result<Option<Value>> {
    let mut buf = vec![];
    loop {
        if reader.buffer().is_empty() {
            wait(reader.get_ref())?;
        }
        let more = match reader.fill_buf() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            more => more?,
        };
        let (used, whole) = match more.iter().position(|b| *b == b'\n') {
            Some(at) => (at + 1, true),
            None => (more.len(), more.is_empty()),
        };
        buf.extend_from_slice(&more[..used]);
        reader.consume(used);
        ensure!(buf.len() <= 65536, "oversized adaptor output");
        if whole {
            break;
        }
    }
    if buf.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_slice(&buf).map_err(|_| anyhow::anyhow!("invalid adaptor output"))?,
    ))
}

/// The exit of an adaptor that has said its last. One that stays is killed.
fn exit(child: &mut Child, mut deadline: impl Deadline) -> Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if deadline.passed() {
            let _ = child.kill();
            child.wait()?;
            return Err(deadline.late());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

const REFUSED: &str = "login refused";

/// The most bytes of an adaptor's reason that are shown.
const MAX_REASON: usize = 300;

/// Whether `result` is one that the contract takes for a failed login.
fn failed(result: &Value) -> bool {
    crate::reader::accepts(
        "cmd.seat.login.v1",
        &json!({"args":[],"exit":1,"result":result}),
    )
}

/// The letters and digits of `text`, so that no spacing or punctuation hides a match.
fn plain(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// So many letters and digits in a row are no chance match inside other words.
const PIECE: usize = 8;

/// Whether `text` has `secret` or a piece of it.
fn echoes(text: &str, secret: &str) -> bool {
    let letters = |s: &str| plain(s).chars().collect::<Vec<_>>();
    let (text, secret) = (letters(text), letters(secret));
    let size = secret.len().min(PIECE);
    if size == 0 {
        return true;
    }
    let pieces: HashSet<&[char]> = secret.windows(size).collect();
    text.windows(size).any(|piece| pieces.contains(piece))
}

/// A URL, also without its scheme, a mail address, this host or an IPv4 address. The name
/// of another host alone is none.
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)://|\bhttps?:|\S@\S|\blocalhost\b|\b\d{1,3}(?:\.\d{1,3}){3}\b",
        r"|\b(?:[a-z0-9-]+\.)+[a-z][a-z0-9-]+(?::\d|[/?#%])",
    ))
    .expect("address pattern")
});

fn has_address(text: &str) -> bool {
    let ipv6 = |word: &str| {
        // A colon after it can be the sentence's.
        [word, word.trim_end_matches(['.', ':'])]
            .iter()
            .any(|word| word.parse::<std::net::Ipv6Addr>().is_ok())
    };
    ADDRESS.is_match(text)
        || text
            .split(|c: char| !(c.is_ascii_hexdigit() || c == ':' || c == '.'))
            .any(ipv6)
}

/// Parts of a sign-in address that are the protocol's own words, not of this sign-in.
const PROTOCOL: [&str; 3] = [
    "code=true",
    "response_type=code",
    "code_challenge_method=S256",
];

/// Whether `text` has the address that the person was shown, without its scheme, or a
/// value of its query. One shorter than [`PIECE`] counts only as words of its own: the
/// value `a` is not in `account`.
fn has_issued(text: &str, address: &str) -> bool {
    let Ok(url) = url::Url::parse(address) else {
        return true;
    };
    let words = |s: &str| {
        let words = s.split(|c: char| !c.is_alphanumeric());
        let words = words.filter(|word| !word.is_empty()).map(plain);
        format!(" {} ", words.collect::<Vec<_>>().join(" "))
    };
    let (letters, spaced) = (plain(text), words(text));
    let has = |part: &str| {
        let value = plain(part);
        match value.chars().count() {
            // Of signs alone.
            0 => !part.is_empty() && text.contains(part),
            1..PIECE => spaced.contains(&words(part)),
            _ => letters.contains(&value),
        }
    };
    // As written and decoded. A part without a value is one itself.
    let value = |pair: &str| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        has(if value.is_empty() { name } else { value })
    };
    has(address.strip_prefix("https://").unwrap_or(address))
        || url.fragment().is_some_and(has)
        || url
            .query()
            .unwrap_or_default()
            .split('&')
            .filter(|pair| !PROTOCOL.contains(pair))
            .any(|pair| {
                value(pair)
                    || url::form_urlencoded::parse(pair.as_bytes()).any(|(name, decoded)| {
                        has(if decoded.is_empty() { &name } else { &decoded })
                    })
            })
}

/// What to say of a failed result: its reason, or only that the login was refused where
/// the reason is not plain text or has an address, a credential or one of `codes`.
/// `address` is the one that the person was shown.
fn refusal(result: &Value, address: Option<&str>, codes: &[String]) -> String {
    let why = result["error"].as_str().unwrap_or_default();
    let safe = !why.trim().is_empty()
        && redact::is_plain(why)
        && !has_address(why)
        && !address.is_some_and(|address| has_issued(why, address))
        && redact::credentials(why) == why
        && !codes.iter().any(|code| echoes(why, code));
    if safe {
        let why = redact::cut(redact::redact(why.trim()), MAX_REASON);
        format!("{REFUSED}: {why}")
    } else {
        REFUSED.into()
    }
}

// Only the challenge and the checked reason of a failed login reach the terminal.
// Ignore stderr and never include a raw request, result or pasted input in an error
// or a durable record. Each step after the result, also of a sign-in, or after a
// cancelled paste has a deadline of its own, from `step`: the account's lock is held until then. What waits for the
// person has none.
fn interact<D: Deadline>(
    cmd: Cmd,
    account: &str,
    pasted: bool,
    step: impl Fn() -> D,
) -> Result<()> {
    let mut child = cmd
        .command()
        .stdin(if pasted {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .spawn()?;
    // `None` for a sign-in, else what to say of the failed one.
    let r = (|| -> Result<Option<String>> {
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut codes = vec![];
        let mut issued = None;
        let mut result = line(&mut reader, |_| Ok(()))?.context("no login result")?;
        if result["line"] == "code" {
            let address = result["address"].as_str().context("missing address")?;
            ensure!(
                address.starts_with("https://") && !address.chars().any(char::is_control),
                "invalid login address"
            );
            eprintln!("Open {address}");
            issued = Some(address.to_owned());
            if let Some(code) = result["code"].as_str() {
                ensure!(!code.chars().any(char::is_control), "invalid device code");
                eprintln!("Enter {code}");
                codes.push(code.to_owned());
            }
            let mut cancelled = false;
            if pasted {
                let output = reader.get_ref().as_raw_fd();
                let read = if !reader.buffer().is_empty() {
                    Err(crate::tty::cancelled())
                } else if io::stdin().is_terminal() {
                    crate::tty::read_secret("Paste code: ", output)
                } else {
                    crate::tty::paste(io::stdin().as_raw_fd(), output)
                        .map(|code| Some(code.trim_end_matches('\r').to_owned()))
                };
                cancelled = read.as_ref().is_err_and(crate::tty::is_cancelled);
                if !cancelled {
                    let code = read?.context("missing terminal")?;
                    ensure!(
                        !code.is_empty()
                            && code.len() < 4096
                            && !code.chars().any(char::is_control),
                        "invalid pasted code"
                    );
                    let mut input = child.stdin.take().context("login input closed")?;
                    let sent = writeln!(input, "{code}");
                    codes.push(code);
                    // An adaptor that ended before it read the code may have said why.
                    if let Err(e) = sent
                        && e.kind() != io::ErrorKind::BrokenPipe
                    {
                        return Err(e.into());
                    }
                }
            }
            if cancelled {
                // What woke the paste may be a part of a line, and the adaptor may wait
                // for its input to end.
                drop(child.stdin.take());
                result = line(&mut reader, within(step()))?.context("adaptor cancelled login")?;
                ensure!(failed(&result), "adaptor cancelled login");
            } else {
                result = line(&mut reader, |_| Ok(()))?.context("no sign-in result")?;
            }
        }
        let signed_in = crate::reader::accepts(
            "cmd.seat.login.v1",
            &json!({
                "args":[],"exit":0,"result":result,
                "request":{"account":account,"by":if pasted {"pasted"} else {"device"}}
            }),
        ) && result["account"] == account
            && result["signed_in"] == true;
        ensure!(signed_in || failed(&result), REFUSED);
        // No code is wanted any more. The result is the last line.
        drop(child.stdin.take());
        let more = line(&mut reader, within(step()))?;
        ensure!(more.is_none(), REFUSED);
        Ok((!signed_in).then(|| refusal(&result, issued.as_deref(), &codes)))
    })();
    if r.is_err() {
        let _ = child.kill();
    }
    let status = exit(&mut child, step());
    // Why the login failed says more than how its adaptor ended.
    let refusal = r?;
    let status = status?;
    if let Some(refusal) = refusal {
        // The contract gives a reason with exit 1 alone.
        ensure!(status.code() == Some(1), REFUSED);
        bail!("{refusal}");
    }
    ensure!(status.success(), "adaptor failed");
    Ok(())
}

/// `host` is open to read, and unlocked before anything here takes long. The lock of the
/// account is held until its file is written, and the host file is not touched.
pub fn install(
    host: &Host,
    account: &str,
    runtime: &str,
    user: &str,
    pasted: bool,
    reauth: bool,
) -> Result<()> {
    ensure!(account_ok(account), "invalid account");
    ensure!(host.role != Role::Build, "a build home takes no login");
    let settings = host.settings()?;
    let cmd = adaptor(host, &settings, user, runtime)?;
    // A further user has an adaptor of their own, which no stage here replaces.
    let staged = (user == settings.user).then_some(runtime);
    // Root sets a login apart first and hands over then: one of the two sees the other.
    let _pending = logins::signing_in(host, user, staged)?;
    crate::console::no_agent(&host.root, user)?;
    host.unlock()?;
    if user != settings.user {
        crate::places::check(host, &cmd)?;
    }
    let describe = ask(&RealSystem, &cmd, settings.limits, &["describe", "--json"])?;
    ensure!(
        describe.ok() && !describe.stdout_invalid,
        "adaptor unavailable"
    );
    let value: Value = serde_json::from_str(&describe.stdout)
        .map_err(|_| anyhow::anyhow!("invalid describe result"))?;
    ensure!(
        value["runtime"] == runtime && crate::reader::success("cmd.seat.describe.v1", &value),
        "wrong adaptor"
    );
    let available = value["login_dir"]["available"]
        .as_bool()
        .context("missing login capability")?;
    // Such a CLI could keep it in the person's own keychain, over their own sign-in.
    ensure!(
        host.role != Role::Single || available,
        "{runtime} has no login directory of its own on this Mac, so its sign-in could replace \
         yours. A single-user Mac takes no login of it"
    );
    let held = logins::hold(host, account, (!available).then_some((user, runtime)))?;
    held.replaceable()?;
    let mut found = logins::read(host, &settings.logins)?;
    // This sign-in replaces it.
    found.faults.remove(&logins::shown(account));
    let registered = if available {
        found.logins
    } else {
        // One that cannot be read could be the native login.
        found.whole()?
    };
    for (name, old) in &registered {
        if name == account {
            ensure!(
                old.user == user && old.runtime == runtime && old.login_dir == available,
                "login collision"
            );
            if !reauth {
                let usage = ask(
                    &RealSystem,
                    &cmd,
                    settings.limits,
                    &["usage", "--account", account, "--json"],
                )?;
                let row = serde_json::from_str::<Value>(&usage.stdout).unwrap_or_default();
                ensure!(
                    usage.ok()
                        && !usage.stdout_invalid
                        && crate::reader::success("cmd.seat.usage.v1", &row)
                        && row["runtime"] == runtime
                        && row["host"] == settings.host
                        && row["login"] == account
                        && row.get("replaced_by").is_none(),
                    "cannot verify existing sign-in, use --reauth to sign in again"
                );
                return Ok(());
            }
        } else if old.user == user && old.runtime == runtime {
            ensure!(
                old.login_dir && available,
                "only one native login per user and runtime"
            );
        }
    }
    let by = if pasted { "pasted" } else { "device" };
    let limit = Duration::from_secs(settings.limits.command_seconds.into());
    let step = || Until::after(limit);
    let dir = host.base.join("logins");
    if user == settings.user {
        let root = files::directory(&dir, false)?;
        files::child_dir(&root, &dir.join(account), true)?;
        let path = dir.join(format!(".request-{}", hgl_ai_kit::hub::new_id()));
        let request = json!({"account":account,"by":by}).to_string();
        host.managed.write(&path, &request, None)?;
        let result = interact(
            cmd.args([
                "login",
                "--request",
                path.to_str().context("invalid login path")?,
                "--json",
            ]),
            account,
            pasted,
            step,
        );
        host.managed.remove_temp(&path)?;
        result?;
        files::child_dir(&root, &dir.join(account), false)?;
    } else {
        interact(cmd.args(["login", account, by]), account, pasted, step)?;
    }
    held.register(&Login {
        user: user.into(),
        runtime: runtime.into(),
        login_dir: available,
    })
}

/// Take the registration away. The sign-in of the CLI itself stays in its directory.
pub fn remove(host: &Host, account: &str) -> Result<()> {
    if logins::remove(host, &host.settings()?.logins, account)? {
        report!("{account} is removed. The sign-in of its CLI stays");
    } else {
        report!("{account} is not registered here");
    }
    Ok(())
}

pub fn root_script(home: &std::path::Path, bridge: &str, user: &str) -> Result<()> {
    ensure!(
        valid_user(bridge) && valid_user(user) && bridge != user,
        "invalid service accounts"
    );
    crate::console::no_agent(&crate::root_of(home), user)?;
    let digest = crate::client::digest(&std::fs::read(std::env::current_exe()?)?);
    report!(
        "{}",
        include_str!("further-user.sh")
            .replace("@DIGEST@", &digest)
            .replace("@PLACES@", crate::places::ROOT)
            .replace(
                "@REGISTRY_MODE@",
                &format!("{:o}", crate::places::REGISTRY_MODE)
            )
            .replace("@BRIDGE@", bridge)
            .replace("@USER@", user)
            .trim_end()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn a_failed_login_says_why() {
        let example: Value = serde_json::from_str(include_str!(
            "../../../contracts/seat/cmd.seat.login.v1.examples/ok/timed-out.json"
        ))
        .unwrap();
        assert!(failed(&example["result"]));
        let codes = ["pasted-code-0f3a".to_owned()];
        assert_eq!(
            refusal(&example["result"], None, &codes),
            "login refused: no code entered"
        );
        for result in [
            json!({}),
            json!({"error": ""}),
            json!({"error": 1}),
            json!({"error": "no", "code": "unknown"}),
            json!({"account": "claude-b", "signed_in": true}),
        ] {
            assert!(!failed(&result), "{result}");
        }
    }

    #[test]
    fn an_unsafe_reason_is_not_shown() {
        let codes = ["Zq81mXw2Lk#st4te77Yp".to_owned(), "AB-1".to_owned()];
        for why in [
            "bad code Zq81mXw2Lk#st4te77Yp",
            "bad code zq81mxw2lk%23st4te77yp",
            "bad code Zq81 mXw2 Lk",
            "bad state st4te77Yp",
            "cut short: 81mXw2Lk...",
            "bad code AB1",
            "first line\nsecond line",
            "\tthe account is locked",
            "the account is locked\n",
            "\u{1b}[31mred",
            "turned \u{202e}round",
            "token=abcdefgh",
            " ",
        ] {
            let said = refusal(&json!({"error": why}), None, &codes);
            assert_eq!(said, REFUSED, "{why:?}");
        }
        // A code without a letter or digit cannot be looked for.
        assert_eq!(
            refusal(&json!({"error": "no"}), None, &["##".into()]),
            REFUSED
        );
    }

    #[test]
    fn no_address_is_shown_with_or_without_its_scheme() {
        let issued = "https://login.example/authorize?code=true&response_type=code\
                      &state=opaque&challenge=k3Jd82hQ&nonce=K3jd82&next=a%2Fb";
        let say = |why: &str| refusal(&json!({"error": why}), Some(issued), &[]);
        for why in [
            "open https://login.example/authorize",
            "open login.example/authorize?state=opaque",
            "open other.example:8443",
            "open localhost/callback",
            "open 127.0.0.1:4000",
            "open login.example%2Fauthorize",
            "bad state=opaque",
            "bad state: opaque",
            "bad challenge k3Jd82hQ",
            "no seat for person@mail.example",
            "invalid callback value K3jd82",
            "invalid callback value a/b",
            "invalid callback value a%2Fb",
            "callback failed at 127.0.0.1",
            "callback failed at 127.0.0.1: refused",
            "callback failed at ::1",
            "callback failed at [fe80::1]: refused",
            "callback failed at localhost",
        ] {
            assert_eq!(say(why), REFUSED, "{why:?}");
        }
        for why in [
            "no code was pasted",
            "cannot reach login.example",
            "reading auth.json: Permission denied (os error 13)",
        ] {
            assert_eq!(say(why), format!("{REFUSED}: {why}"));
        }
    }

    #[test]
    fn a_short_issued_value_is_found_only_as_a_word_of_its_own() {
        let say = |state: &str, why: &str| {
            let issued = format!("https://login.example/authorize?state={state}");
            refusal(&json!({"error": why}), Some(&issued), &[])
        };
        let why = "the account is locked";
        for state in ["a", "lock", "is-lock", "count"] {
            assert_eq!(say(state, why), format!("{REFUSED}: {why}"), "{state}");
        }
        for (state, why) in [
            ("a", "invalid state a"),
            ("a", "invalid state (A)."),
            ("K3jd82", "K3jd82 is no valid state"),
            ("K3jd82", "invalid state_K3jd82"),
            ("K3-jd", "invalid state 'K3-jd'"),
            // A long one is found inside a word too.
            ("k3Jd82hQ", "invalid statek3Jd82hQx"),
        ] {
            assert_eq!(say(state, why), REFUSED, "{state} {why}");
        }
    }

    #[test]
    fn each_read_of_a_line_is_waited_for_and_the_wait_can_end_it() {
        let parts = || {
            let first = &b"{\"error\":"[..];
            BufReader::new(first.chain(&b"\"no\"}\n"[..]))
        };
        let mut waits = 0;
        let whole = line(&mut parts(), |_| {
            waits += 1;
            Ok(())
        });
        assert_eq!(whole.unwrap(), Some(json!({"error": "no"})));
        assert_eq!(waits, 2);
        // The first part is there, and the rest does not come.
        let mut left = 1;
        let error = line(&mut parts(), |_| {
            ensure!(left > 0, late(Duration::from_secs(60)));
            left -= 1;
            Ok(())
        });
        assert_eq!(
            error.unwrap_err().to_string(),
            "adaptor did not end its login within 60 s (limits.command_seconds)"
        );
    }

    #[test]
    fn a_shown_reason_is_bounded_and_names_no_home() {
        let long = refusal(&json!({"error": "é ".repeat(1000)}), None, &[]);
        assert!(long.len() <= REFUSED.len() + 2 + MAX_REASON && long.ends_with('…'));
        // The code is looked for in the whole reason, also past what is shown.
        let hidden = format!("{} pasted-code-0f3a", "no ".repeat(200));
        let codes = ["pasted-code-0f3a".to_owned()];
        assert_eq!(refusal(&json!({"error": hidden}), None, &codes), REFUSED);
        let home = ["", "home", "person", "logins"].join("/");
        assert_eq!(
            refusal(&json!({"error": format!("cannot open {home}")}), None, &[]),
            "login refused: cannot open [redacted]"
        );
    }

    #[test]
    fn an_adaptor_has_time_to_end_its_own_cli_and_an_expiry_says_so() {
        struct Record(RefCell<Vec<Cmd>>, Output);
        impl System for Record {
            fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
                self.0.borrow_mut().push(cmd.clone());
                Ok(self.1.clone())
            }
        }
        let adaptor = Cmd::new("seat-x");
        let args = ["usage", "--account", "one", "--json"];
        let set = Limits {
            adaptor_seconds: 7,
            ..Limits::default()
        };
        for (limits, seconds) in [(Limits::default(), 300), (set, 7)] {
            let answered = Record(RefCell::default(), Output::success("{}"));
            assert_eq!(
                ask(&answered, &adaptor, limits, &args).unwrap().stdout,
                "{}"
            );
            let limit = Duration::from_secs(seconds);
            let expected = adaptor.clone().args(args).time_limit(Some(limit));
            assert_eq!(answered.0.into_inner(), [expected]);
            let expired = Record(RefCell::default(), Output::expired());
            let error = ask(&expired, &adaptor, limits, &args).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("adaptor ran out of time after {seconds} s (limits.adaptor_seconds)")
            );
        }
    }
}

crate::integration_items!("src_login.rs");
