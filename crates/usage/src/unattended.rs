//! Launch policy for CLIs running without an operator.
use std::ffi::OsStr;
use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};

use hgl_ai_proto::Runtime;

use crate::auth::ProbeCredentials;

pub const ENV: &[(&str, &str)] = &[
    ("BROWSER", "/usr/bin/false"),
    ("GH_BROWSER", "/usr/bin/false"),
    ("GH_PROMPT_DISABLED", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_ASKPASS", "/bin/false"),
    ("SSH_ASKPASS", "/bin/false"),
    // A tool can allocate a new tty inside the turn. Force askpass even without DISPLAY.
    ("SSH_ASKPASS_REQUIRE", "force"),
    ("GCM_INTERACTIVE", "never"),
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

pub fn command(program: impl AsRef<OsStr>) -> io::Result<Command> {
    let mut cmd = Command::new(program);
    cmd.envs(ENV.iter().copied())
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

/// agy's models subcommand checks the saved login without entering OAuth.
/// The main invocation also runs in noninteractive mode if the login changes
/// after this check. Never return the CLI's diagnostic or sign-in URL.
pub fn auth_probe(
    credentials: &ProbeCredentials,
    rt: Runtime,
) -> Result<Option<&'static str>, &'static str> {
    if !credentials.present(rt) {
        return Err("not signed in");
    }
    Ok((rt == Runtime::Agy).then_some("models"))
}

pub fn agy_has_models(ok: bool, stdout: &[u8]) -> bool {
    ok && String::from_utf8_lossy(stdout)
        .lines()
        .map(str::trim)
        .any(|line| !line.is_empty() && !line.starts_with("Fetching"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_git_credentials_cannot_prompt() {
        let cmd = command("git").unwrap();
        let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        for (key, value) in [
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_ASKPASS", "/bin/false"),
            ("SSH_ASKPASS", "/bin/false"),
            ("SSH_ASKPASS_REQUIRE", "force"),
            ("GCM_INTERACTIVE", "never"),
        ] {
            assert_eq!(envs[OsStr::new(key)], Some(OsStr::new(value)), "{key}");
        }
    }

    #[test]
    fn macos_forces_agy_file_token_storage() {
        let cmd = command("agy").unwrap();
        let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        let expected = cfg!(target_os = "macos").then_some(Some(OsStr::new("1")));
        assert_eq!(
            envs.get(OsStr::new("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"))
                .copied(),
            expected
        );
    }
}
