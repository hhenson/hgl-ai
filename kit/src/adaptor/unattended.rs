//! Launch policy for CLIs running without an operator: v2's
//! `crates/usage/src/unattended.rs`, its shared half (`ENV`, `command`).

use std::ffi::{OsStr, OsString};
use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};

pub const ENV: &[(&str, &str)] = &[("BROWSER", "/usr/bin/false")];

/// A pipe already at EOF. Unlike /dev/null, this identifies a noninteractive
/// caller to the CLI. Commands carrying a request replace it with a finite pipe.
fn closed_stdin() -> io::Result<Stdio> {
    let (read, write) = io::pipe()?;
    drop(write);
    Ok(read.into())
}

/// The CLI in a session of its own (so it leads its process group), with no terminal.
/// Apply the adaptor's unattended overrides last, after the inherited environment.
pub fn command(
    program: impl AsRef<OsStr>,
    env: &[(OsString, OsString)],
    overrides: &[(&str, &str)],
) -> io::Result<Command> {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .envs(env.iter().map(|(key, value)| (key, value)))
        .envs(ENV.iter().copied())
        .envs(overrides.iter().copied())
        .stdin(closed_stdin()?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A redirected stdin alone still leaves /dev/tty accessible to a login helper.
    // SAFETY: setsid is async-signal-safe and runs only in the child.
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v2's platform-specific token storage override, supplied by the adaptor.
    #[test]
    fn macos_forces_file_token_storage() {
        let overrides = &[
            ("HEADLESS", "1"),
            #[cfg(target_os = "macos")]
            ("FORCE_FILE_TOKEN_STORAGE", "1"),
        ];
        let cmd = command("agent", &[("HEADLESS".into(), "0".into())], overrides).unwrap();
        let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        assert_eq!(envs[OsStr::new("HEADLESS")], Some(OsStr::new("1")));
        let expected = cfg!(target_os = "macos").then_some(Some(OsStr::new("1")));
        assert_eq!(
            envs.get(OsStr::new("FORCE_FILE_TOKEN_STORAGE")).copied(),
            expected
        );
    }
}
