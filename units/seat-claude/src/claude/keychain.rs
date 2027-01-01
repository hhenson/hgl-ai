//! No start of the CLI reaches a keychain (hgl-ai#5426).
//!
//! On macOS the CLI keeps a sign-in in the user's keychain, and in `.credentials.json` of
//! its configuration directory only where the keychain rejects the write (the vendor's
//! authentication page, "Credential management"). It has no setting for that. So each CLI
//! runs under a Seatbelt profile that denies the keychains, and a login is a file in its
//! own directory, as on Linux. A CLI that does not fall back signs nobody in: `login` looks
//! for the file.
//!
//! The profile also denies the start of `security`, by which the CLI reaches a keychain.
//! For an account without a login keychain that program does not fail when it is kept from
//! the keychains: it has the system ask the person at the screen, and waits, so the CLI
//! never falls back (hgl-ai#6561).
//!
//! No profile can be put in another one. In a sandbox that denies the keychains itself, as
//! `cap`'s does, the CLI starts as it is. In one that does not, it does not start.
//!
//! The CLI's own renewal wants the keychain there, so [`super::renewal`] has another way.

use std::ffi::OsString;
use std::io;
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
(deny process-exec* (literal "/usr/bin/security"))
(deny file-write* (subpath (string-append (param "SYSTEM_LIBRARY") "/Keychains")))
(deny file-read* file-write*
  (regex (string-append "^/.+" (param "SYSTEM_LIBRARY") "/Keychains(/|$)")))
(allow file-read* (subpath (string-append "/System" (param "SYSTEM_LIBRARY") "/Keychains")))
"#;

#[cfg(target_os = "macos")]
mod enclosing {
    use std::ffi::{CStr, CString, OsStr};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};

    #[link(name = "sandbox")]
    unsafe extern "C" {
        fn sandbox_check(
            pid: libc::pid_t,
            op: *const libc::c_char,
            kind: libc::c_int,
            ...
        ) -> libc::c_int;
    }

    /// Whether this process is in a sandbox already, as `seat-agy` asks it.
    pub fn confined() -> bool {
        // SAFETY: null operation, no filter, our own PID.
        unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) == 1 }
    }

    /// Whether that sandbox denies the user's keychains, asked as cap's `seatbelt/probe.rs`
    /// asks. Anything but a clear denial is none.
    pub fn denies_keychains() -> bool {
        let Some(dir) = home().map(|h| h.join("Library/Keychains")) else {
            return false;
        };
        [c"com.apple.securityd.xpc", c"com.apple.secd"]
            .iter()
            .all(|name| denies(c"mach-lookup", 0x4000_0002, name))
            && [dir.join("login.keychain-db"), dir]
                .iter()
                .all(|path| denies_path(path))
    }

    fn denies_path(path: &Path) -> bool {
        CString::new(path.as_os_str().as_bytes()).is_ok_and(|path| {
            [c"file-read-data", c"file-write-data"]
                .iter()
                .all(|op| denies(op, 0x4000_0001, &path))
        })
    }

    /// `kind`: a path or a service's name, and no report of the denial.
    fn denies(op: &CStr, kind: libc::c_int, what: &CStr) -> bool {
        // SAFETY: both filters take one live NUL-terminated string.
        unsafe { sandbox_check(libc::getpid(), op.as_ptr(), kind, what.as_ptr()) == 1 }
    }

    /// The home directory of the account: `HOME` in a sandbox can be a private one.
    fn home() -> Option<PathBuf> {
        let mut row = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut buffer: Vec<libc::c_char> = vec![0; 16 * 1024];
        let mut found = std::ptr::null_mut();
        // SAFETY: each pointer is valid for the call, and the length is the buffer's.
        let failed = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                row.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut found,
            )
        };
        if failed != 0 || found.is_null() {
            return None;
        }
        // SAFETY: a row was found, so it is filled in; its strings are in `buffer`.
        let dir = unsafe { CStr::from_ptr((*found).pw_dir) };
        Some(PathBuf::from(OsStr::from_bytes(dir.to_bytes()))).filter(|d| d.is_absolute())
    }
}

#[cfg(not(target_os = "macos"))]
mod enclosing {
    pub fn confined() -> bool {
        false
    }

    pub fn denies_keychains() -> bool {
        false
    }
}

pub use enclosing::confined;

/// Have `spec` start without the keychains, or not at all. A CLI that is not there stays as
/// it is, so that its start fails as one that is not installed.
pub(super) fn keep_out(spec: &mut CmdSpec) -> io::Result<()> {
    if !PREFERRED || !there(spec) {
        return Ok(());
    }
    if !confined() {
        wrap(spec);
    } else if !enclosing::denies_keychains() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the sandbox around this command allows the user's keychains: run it outside",
        ));
    }
    Ok(())
}

/// Whether the CLI is there. Without a `PATH` the system looks in its own two directories,
/// and `missing_program` does not say.
fn there(spec: &CmdSpec) -> bool {
    if spec.env.iter().any(|(k, _)| k == "PATH") {
        return missing_program(spec).is_none();
    }
    let mut spec = spec.clone();
    spec.env.push(("PATH".into(), "/usr/bin:/bin".into()));
    missing_program(&spec).is_none()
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

/// The CLI for a call apart from a turn: unattended, without the keychains, and in `cwd`,
/// where one is given.
pub(super) fn command(
    program: &Path,
    env: &[(OsString, OsString)],
    cwd: Option<&Path>,
) -> io::Result<Command> {
    let mut spec = CmdSpec {
        program: program.to_path_buf(),
        args: Vec::new(),
        env: env.to_vec(),
        cwd: match cwd {
            Some(cwd) => cwd.to_path_buf(),
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        },
        input: Vec::new(),
    };
    keep_out(&mut spec)?;
    let mut cmd = unattended::command(&spec.program, env, super::UNATTENDED)?;
    cmd.args(&spec.args);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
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
        let cmd = command(Path::new("/nonexistent/claude"), &[], None).unwrap();
        assert_eq!(cmd.get_program(), "/nonexistent/claude");
        assert_eq!(cmd.get_args().count(), 0);
    }

    #[test]
    fn the_cli_is_looked_for_where_its_start_looks() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let cli = d.path().join("claude-for-tests");
        std::fs::write(&cli, "").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let spec = |program: &str, path: Option<&Path>, cwd: &Path| CmdSpec {
            program: program.into(),
            args: Vec::new(),
            env: path
                .map(|p| ("PATH".into(), p.into()))
                .into_iter()
                .collect(),
            cwd: cwd.into(),
            input: Vec::new(),
        };
        let root = Path::new("/");
        assert!(there(&spec("claude-for-tests", Some(d.path()), root)));
        assert!(!there(&spec("sh", Some(d.path()), root)));
        // With no PATH: the system's own directories.
        assert!(there(&spec("sh", None, root)));
        assert!(!there(&spec("claude-for-tests", None, root)));
        // A path is taken from the directory of the start.
        assert!(there(&spec("./claude-for-tests", None, d.path())));
        assert!(!there(&spec("./claude-for-tests", None, root)));
    }
}
