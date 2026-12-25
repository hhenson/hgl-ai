//! No start of the CLI reaches a keychain (hgl-ai#5426).
//!
//! On macOS the CLI keeps a sign-in in the user's keychain, and in `.credentials.json` of
//! its configuration directory only where the keychain rejects the write (the vendor's
//! authentication page, "Credential management"). It has no setting for that. So each CLI
//! runs under a Seatbelt profile that denies the keychains, and a login is a file in its
//! own directory, as on Linux. A CLI that does not fall back signs nobody in: `login` looks
//! for the file.
//!
//! No profile can be put in another one. In `cap`'s, which denies the keychains itself, the
//! CLI starts as it is.
//!
//! The CLI's own renewal wants the keychain there, so [`super::renewal`] has another way.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use hgl_ai_kit::adaptor::proc::{CmdSpec, missing_program};
use hgl_ai_kit::adaptor::unattended;

/// Whether the CLI of this platform prefers a keychain to the login's directory.
pub const PREFERRED: bool = cfg!(target_os = "macos");

const EXEC: &str = "/usr/bin/sandbox-exec";
/// A parameter of the profile, as cap gives it.
const LIBRARY: &str = "SYSTEM_LIBRARY=/Library";

/// The file rules and services are those of cap's `deny-last.sb`, for a home directory at
/// any place. The system's own keychains hold the root certificates and stay readable.
const PROFILE: &str = r#"(version 1)
(allow default)
(deny mach-lookup
  (global-name "com.apple.securityd.xpc")
  (global-name "com.apple.secd")
  (global-name "com.apple.security.agent")
  (global-name "com.apple.security.authhost"))
(deny file-write* (subpath (string-append (param "SYSTEM_LIBRARY") "/Keychains")))
(deny file-read* file-write*
  (regex (string-append "^/.+" (param "SYSTEM_LIBRARY") "/Keychains(/|$)")))
(allow file-read* (subpath (string-append "/System" (param "SYSTEM_LIBRARY") "/Keychains")))
"#;

/// Whether this process is in a sandbox already, as `seat-agy` asks it.
#[cfg(target_os = "macos")]
pub fn confined() -> bool {
    #[link(name = "sandbox")]
    unsafe extern "C" {
        fn sandbox_check(
            pid: libc::pid_t,
            op: *const libc::c_char,
            kind: libc::c_int,
            ...
        ) -> libc::c_int;
    }
    // SAFETY: null operation, no filter, our own PID.
    unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) == 1 }
}

#[cfg(not(target_os = "macos"))]
pub fn confined() -> bool {
    false
}

/// Have `spec` start without the keychains. A CLI that is not there stays as it is, so that
/// its start fails as one that is not installed.
pub(super) fn keep_out(spec: &mut CmdSpec) {
    if PREFERRED && !confined() && missing_program(spec).is_none() {
        wrap(spec);
    }
}

fn wrap(spec: &mut CmdSpec) {
    let program = std::mem::replace(&mut spec.program, EXEC.into());
    let before: [OsString; 5] = [
        "-D".into(),
        LIBRARY.into(),
        "-p".into(),
        PROFILE.into(),
        program.into(),
    ];
    spec.args.splice(0..0, before);
}

/// The CLI for a call apart from a turn: unattended, and without the keychains.
pub(super) fn command(program: &Path, env: &[(OsString, OsString)]) -> std::io::Result<Command> {
    let mut spec = CmdSpec {
        program: program.to_path_buf(),
        args: Vec::new(),
        env: env.to_vec(),
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        input: Vec::new(),
    };
    keep_out(&mut spec);
    let mut cmd = unattended::command(&spec.program, env, super::UNATTENDED)?;
    cmd.args(&spec.args);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cli_and_its_arguments_follow_the_profile() {
        let mut spec = CmdSpec {
            program: "claude".into(),
            args: vec!["auth".into(), "login".into()],
            env: Vec::new(),
            cwd: "/".into(),
            input: Vec::new(),
        };
        wrap(&mut spec);
        assert_eq!(spec.program, Path::new(EXEC));
        assert_eq!(
            spec.args,
            ["-D", LIBRARY, "-p", PROFILE, "claude", "auth", "login"]
        );
    }

    #[test]
    fn a_cli_that_is_not_there_is_started_as_it_is() {
        let cmd = command(Path::new("/nonexistent/claude"), &[]).unwrap();
        assert_eq!(cmd.get_program(), "/nonexistent/claude");
        assert_eq!(cmd.get_args().count(), 0);
    }
}
