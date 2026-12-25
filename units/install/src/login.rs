use crate::{
    client::{Host, Limits, Login, Role, Settings},
    files,
    sys::{Cmd, Output, RealSystem, System},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::adaptor::binding::account_ok;
use serde_json::{Value, json};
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

// Only the challenge reaches the terminal. Ignore stderr and never include
// raw request, result or pasted input in an error or a durable record.
fn interact(cmd: Cmd, account: &str, pasted: bool) -> Result<()> {
    let mut child = cmd
        .command()
        .stdin(if pasted {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .spawn()?;
    let r = (|| -> Result<()> {
        let mut reader = BufReader::new(child.stdout.take().unwrap());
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
            }
            if pasted {
                ensure!(reader.buffer().is_empty(), "adaptor cancelled login");
                let output = reader.get_ref().as_raw_fd();
                let code = if std::io::stdin().is_terminal() {
                    crate::tty::read_secret("Paste code: ", output)?.context("missing terminal")?
                } else {
                    crate::tty::paste(std::io::stdin().as_raw_fd(), output)?
                        .trim_end_matches('\r')
                        .to_owned()
                };
                ensure!(
                    !code.is_empty() && code.len() < 4096 && !code.chars().any(char::is_control),
                    "invalid pasted code"
                );
                writeln!(child.stdin.take().context("login input closed")?, "{code}")?;
            }
            result = line(&mut reader)?.context("no sign-in result")?;
        }
        ensure!(
            crate::reader::accepts(
                "cmd.seat.login.v1",
                &json!({
                    "args":[],"exit":0,"result":result,
                    "request":{"account":account,"by":if pasted {"pasted"} else {"device"}}
                })
            ) && result["account"] == account
                && result["signed_in"] == true
                && line(&mut reader)?.is_none(),
            "login refused"
        );
        Ok(())
    })();
    if r.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    r?;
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
