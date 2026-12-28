use crate::{
    client::{Host, Limits, Login, Role, Settings},
    files,
    sys::{Cmd, Output, RealSystem, System},
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{adaptor::binding::account_ok, redact};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::process::Stdio;
use std::time::Duration;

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

fn line(reader: &mut impl BufRead) -> Result<Option<Value>> {
    let mut buf = vec![];
    if reader.take(65537).read_until(b'\n', &mut buf)? == 0 {
        return Ok(None);
    }
    ensure!(buf.len() <= 65536, "oversized adaptor output");
    Ok(Some(
        serde_json::from_slice(&buf).map_err(|_| anyhow::anyhow!("invalid adaptor output"))?,
    ))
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

/// Whether `text` has `secret` or a piece of it, however it is spaced or punctuated.
fn echoes(text: &str, secret: &str) -> bool {
    const PIECE: usize = 8;
    let plain = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<Vec<_>>()
    };
    let (text, secret) = (plain(text), plain(secret));
    let size = secret.len().min(PIECE);
    if size == 0 {
        return true;
    }
    let pieces: HashSet<&[char]> = secret.windows(size).collect();
    text.windows(size).any(|piece| pieces.contains(piece))
}

/// What to say of a failed result: its reason, or only that the login was refused
/// where the reason is not plain text or has an address, a credential or one of `codes`.
fn refusal(result: &Value, codes: &[String]) -> String {
    let why = result["error"].as_str().unwrap_or_default().trim();
    let safe = !why.is_empty()
        && redact::is_plain(why)
        && !why.contains("://")
        && redact::credentials(why) == why
        && !codes.iter().any(|code| echoes(why, code));
    if safe {
        let why = redact::cut(redact::redact(why), MAX_REASON);
        format!("{REFUSED}: {why}")
    } else {
        REFUSED.into()
    }
}

// Only the challenge and the checked reason of a failed login reach the terminal.
// Ignore stderr and never include a raw request, result or pasted input in an error
// or a durable record.
fn interact(cmd: Cmd, account: &str, pasted: bool) -> Result<()> {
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
        let mut result = line(&mut reader)?.context("no login result")?;
        if result["line"] == "code" {
            let address = result["address"].as_str().context("missing address")?;
            ensure!(
                address.starts_with("https://") && !address.chars().any(char::is_control),
                "invalid login address"
            );
            eprintln!("Open {address}");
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
                } else if std::io::stdin().is_terminal() {
                    crate::tty::read_secret("Paste code: ", output)
                } else {
                    crate::tty::paste(std::io::stdin().as_raw_fd(), output)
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
                        && e.kind() != std::io::ErrorKind::BrokenPipe
                    {
                        return Err(e.into());
                    }
                }
            }
            result = line(&mut reader)?.context(if cancelled {
                "adaptor cancelled login"
            } else {
                "no sign-in result"
            })?;
            ensure!(!cancelled || failed(&result), "adaptor cancelled login");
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
        ensure!(line(&mut reader)?.is_none(), REFUSED);
        Ok((!signed_in).then(|| refusal(&result, &codes)))
    })();
    if r.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    if let Some(refusal) = r? {
        // The contract gives a reason with exit 1 alone.
        ensure!(status.code() == Some(1), REFUSED);
        bail!(refusal);
    }
    ensure!(status.success(), "adaptor failed");
    Ok(())
}

pub fn install(
    host: &mut Host,
    account: &str,
    runtime: &str,
    user: &str,
    pasted: bool,
    reauth: bool,
) -> Result<()> {
    ensure!(account_ok(account), "invalid account");
    crate::console::no_agent(user)?;
    let mut settings = host.settings()?;
    let cmd = adaptor(host, &settings, user, runtime)?;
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
    for (name, old) in &settings.logins {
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
    let dir = host.base.join("logins");
    if user == settings.user {
        let root = files::directory(&dir, false)?;
        files::child_dir(&root, account, true)?;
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
        );
        host.managed.remove_temp(&path)?;
        result?;
        files::child_dir(&root, account, false)?;
    } else {
        interact(cmd.args(["login", account, by]), account, pasted)?;
    }
    settings.logins.insert(
        account.to_owned(),
        Login {
            user: user.into(),
            runtime: runtime.into(),
            login_dir: available,
        },
    );
    host.save(&settings)
}

pub fn root_script(bridge: &str, user: &str) -> Result<()> {
    ensure!(
        valid_user(bridge) && valid_user(user) && bridge != user,
        "invalid service accounts"
    );
    crate::console::no_agent(user)?;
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
            refusal(&example["result"], &codes),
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
            "open https://login.example/authorize",
            "first line\nsecond line",
            "\u{1b}[31mred",
            "turned \u{202e}round",
            "token=abcdefgh",
            " ",
        ] {
            assert_eq!(refusal(&json!({"error": why}), &codes), REFUSED, "{why:?}");
        }
        // A code without a letter or digit cannot be looked for.
        assert_eq!(refusal(&json!({"error": "no"}), &["##".into()]), REFUSED);
    }

    #[test]
    fn a_shown_reason_is_bounded_and_names_no_home() {
        let long = refusal(&json!({"error": "é ".repeat(1000)}), &[]);
        assert!(long.len() <= REFUSED.len() + 2 + MAX_REASON && long.ends_with('…'));
        // The code is looked for in the whole reason, also past what is shown.
        let hidden = format!("{} pasted-code-0f3a", "no ".repeat(200));
        let codes = ["pasted-code-0f3a".to_owned()];
        assert_eq!(refusal(&json!({"error": hidden}), &codes), REFUSED);
        let home = ["", "home", "person", "logins"].join("/");
        assert_eq!(
            refusal(&json!({"error": format!("cannot open {home}")}), &[]),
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
