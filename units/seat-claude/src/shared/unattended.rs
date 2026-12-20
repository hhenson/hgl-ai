//! Launch policy for CLIs running without an operator: v2's
//! `crates/usage/src/unattended.rs`, its shared half (`ENV`, `command`). agy's probe
//! (`auth_probe`'s `models`, `agy_has_models`) goes with seat-agy.

use std::ffi::{OsStr, OsString};
use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};

pub const ENV: &[(&str, &str)] = &[
    ("BROWSER", "/usr/bin/false"),
    ("GH_BROWSER", "/usr/bin/false"),
    ("GH_PROMPT_DISABLED", "1"),
    ("AGY_CLI_NONINTERACTIVE_HEADLESS", "1"),
    ("AGY_CLI_INTERACTIVE_HEADLESS", "0"),
    #[cfg(target_os = "macos")]
    ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1"),
];

/// A pipe already at EOF. Unlike /dev/null, this identifies a noninteractive
/// caller to agy. Commands carrying a request replace it with a finite pipe.
fn closed_stdin() -> io::Result<Stdio> {
    let (read, write) = io::pipe()?;
    drop(write);
    Ok(read.into())
}

/// The CLI in a session of its own (so it leads its process group), with no terminal.
pub fn command(program: impl AsRef<OsStr>, env: &[(OsString, OsString)]) -> io::Result<Command> {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .envs(env.iter().map(|(key, value)| (key, value)))
        .envs(ENV.iter().copied())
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

    /// v2's `macos_forces_agy_file_token_storage`: the shared list is the same in every
    /// adaptor.
    #[test]
    fn macos_forces_agy_file_token_storage() {
        let cmd = command("agy", &[]).unwrap();
        let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        let expected = cfg!(target_os = "macos").then_some(Some(OsStr::new("1")));
        assert_eq!(
            envs.get(OsStr::new("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"))
                .copied(),
            expected
        );
    }
}
