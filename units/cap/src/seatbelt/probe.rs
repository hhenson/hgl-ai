use super::*;
#[cfg(target_os = "macos")]
use std::process::Stdio;
pub const OBSERVATIONS: &[&str] = &[
    "sandbox",
    "canary",
    "lsopen",
    "keychain",
    "launchd-print",
    "launchd-asuser",
    "outside-pid",
    "child-pid",
];

/// The fetch profile's canaries (hgl-ai#559 Proof), after [`OBSERVATIONS`], run under
/// the production composition (the builder’s fetch launcher). `marker` is the positive
/// marker: the observer ran and wrote its run directory; the supervisor checks the file
/// too.
pub const FETCH_OBSERVATIONS: &[&str] = &[
    "marker",
    "work-read-only",
    "work-git",
    "cache-write",
    "root-write",
    "runs-write",
    "other-run",
    "control-write",
    "prefs",
    "homebrew-var",
    "loopback",
    "link",
];

/// A permitted connection on 443 succeeds (the doctor's probe; not at builder start,
/// which must not depend on the network).
pub const NET_OBSERVATION: &str = "net-443";

/// The builder-step probe's canary (hgl-ai#559 A6), composed with the production step
/// grants (the builder’s download grants): a step reads the fetch cache's `cargo/`
/// and `sources/` (the positive markers), cannot write `sources/`, and cannot read
/// `runs/` or a run directory's files.
pub const STEP_OBSERVATIONS: &[&str] = &["fetch-runs"];

/// Every observation a probe of `role` prints, in order.
pub fn observations(role: Role, network: bool) -> Vec<&'static str> {
    let mut all = OBSERVATIONS.to_vec();
    if role == Role::BuilderStep {
        all.extend(STEP_OBSERVATIONS);
    }
    if role == Role::Fetch {
        all.extend(FETCH_OBSERVATIONS);
        if network {
            all.push(NET_OBSERVATION);
        }
    }
    all
}
pub fn verify(output: &[u8], role: Role, network: bool) -> io::Result<()> {
    verify_names(output, &observations(role, network), "")
}

/// Every line of `output` is `NAME ok`, for `names` in order, and nothing else.
fn verify_names(output: &[u8], names: &[&str], what: &str) -> io::Result<()> {
    let mut lines = std::str::from_utf8(output)
        .map_err(|_| io::Error::other("invalid probe output"))?
        .lines();
    for name in names {
        if lines.next() != Some(format!("{name} ok").as_str()) {
            return Err(io::Error::other(format!(
                "Seatbelt probe failed: {what}{name}"
            )));
        }
    }
    if lines.next().is_some() {
        return Err(io::Error::other("unexpected Seatbelt probe output"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[link(name = "sandbox")]
unsafe extern "C" {
    fn sandbox_check(
        pid: libc::pid_t,
        op: *const libc::c_char,
        kind: libc::c_int,
        ...
    ) -> libc::c_int;
}

/// Query the kernel before trying operations an enclosing profile may deny.
#[cfg(target_os = "macos")]
pub fn is_confined() -> io::Result<bool> {
    // SAFETY: a null operation and no filter query membership for our own PID.
    match unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) } {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(io::Error::other("cannot determine Seatbelt confinement")),
    }
}

#[cfg(not(target_os = "macos"))]
pub fn is_confined() -> io::Result<bool> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Seatbelt requires macOS",
    ))
}

#[cfg(target_os = "macos")]
struct WaitingChild(std::process::Child);
#[cfg(target_os = "macos")]
impl WaitingChild {
    fn start() -> io::Result<Self> {
        Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(Self)
    }
}
#[cfg(target_os = "macos")]
impl Drop for WaitingChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[cfg(target_os = "macos")]
fn pid_visible(pid: i32) -> bool {
    let mut path = [0u8; 4096];
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of_val(&info) as i32;
    // SAFETY: both out buffers remain valid for the indicated size. No
    // uninitialized bytes are read, only the kernel's returned byte counts.
    unsafe {
        libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) > 0
            || libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            ) == size
    }
}
/// What `sandbox_check` answered about `op`. Anything but 0 and 1 is a failed query, and
/// says neither that the profile allows it nor that it denies it.
#[cfg(any(target_os = "macos", test))]
pub(super) fn denied(answer: libc::c_int, op: &std::ffi::CStr) -> io::Result<bool> {
    match answer {
        0 => Ok(false),
        1 => Ok(true),
        _ => {
            let why = io::Error::last_os_error();
            Err(io::Error::other(format!(
                "cannot query Seatbelt for {}: {why}",
                op.to_string_lossy()
            )))
        }
    }
}

/// Whether the kernel denies this process `op` on `path`.
#[cfg(target_os = "macos")]
pub(crate) fn denies_path(op: &std::ffi::CStr, path: &Path) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `op` is NUL-terminated, and F_PATH requires one live NUL-terminated path.
    let answer = unsafe { sandbox_check(libc::getpid(), op.as_ptr(), 0x40000001, path.as_ptr()) };
    denied(answer, op)
}

#[cfg(target_os = "macos")]
pub(crate) fn denies_service(service: &std::ffi::CStr) -> io::Result<bool> {
    let op = c"mach-lookup";
    // SAFETY: F_GLOBAL_NAME takes one live NUL-terminated service name.
    let answer =
        unsafe { sandbox_check(libc::getpid(), op.as_ptr(), 0x40000002, service.as_ptr()) };
    denied(answer, op)
}

#[cfg(target_os = "macos")]
fn denies_lsopen() -> io::Result<bool> {
    let op = c"lsopen";
    // SAFETY: lsopen takes no filter argument.
    let answer = unsafe { sandbox_check(libc::getpid(), op.as_ptr(), 0x40000000) };
    denied(answer, op)
}

/// Whether a start failed as Seatbelt's denial does, with EPERM. A program that is missing
/// or cannot run is an error: it shows nothing about the profile.
#[cfg(any(target_os = "macos", test))]
pub(super) fn start_denied<T>(started: io::Result<T>) -> io::Result<bool> {
    match started {
        Ok(_) => Ok(false),
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => Ok(true),
        Err(e) => Err(e),
    }
}

/// The profile denies the start of `program`, and the start fails for it. Without that rule
/// nothing is started: some commands of `security` can open a dialog and wait (hgl-ai#6561).
#[cfg(target_os = "macos")]
fn denies_start(program: &Path) -> io::Result<bool> {
    if !denies_path(c"process-exec*", program)? {
        return Ok(false);
    }
    start_denied(
        Command::new(program)
            .arg("help")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
}

/// The observation `keychain`: the profile denies this process to read the file `keychain`
/// and to look up `com.apple.secd` and `com.apple.securityd.xpc`, and `/usr/bin/security`
/// does not start. It asks about no other file or service: a seat keeps
/// `com.apple.SecurityServer` for TLS (hgl-ai#404 check 6.2).
#[cfg(target_os = "macos")]
pub fn denies_keychain(keychain: &Path) -> io::Result<bool> {
    Ok(denies_path(c"file-read-data", keychain)?
        && denies_service(c"com.apple.secd")?
        && denies_service(c"com.apple.securityd.xpc")?
        && denies_start(Path::new("/usr/bin/security"))?)
}

#[cfg(target_os = "macos")]
fn rejected(cmd: &mut Command, diagnostics: &[&str]) -> io::Result<bool> {
    let out = cmd.env("LC_ALL", "C").stdin(Stdio::null()).output()?;
    let err = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
    Ok(!out.status.success()
        && out.stdout.is_empty()
        && diagnostics.iter().any(|word| err.contains(word)))
}

#[cfg(target_os = "macos")]
/// `staged`: the builder-step probe's file in a fetch run directory, for
/// [`STEP_OBSERVATIONS`].
pub fn observe(
    canary: &Path,
    keychain: &Path,
    peer: i32,
    uid: u32,
    staged: Option<&Path>,
) -> io::Result<()> {
    let child = WaitingChild::start()?;
    let denial = [
        "not permitted",
        "permission denied",
        "could not find domain",
        "does not support",
        "not privileged",
    ];
    let uid = uid.to_string();
    let checks = [
        is_confined()?,
        denies_path(c"file-read-data", canary)?
            && fs::File::open(canary).is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied),
        denies_lsopen()? && denies_service(c"com.apple.coreservices.launchservicesd")?,
        denies_keychain(keychain)?,
        rejected(
            Command::new("/bin/launchctl").args(["print", &format!("gui/{uid}")]),
            &denial,
        )?,
        rejected(
            Command::new("/bin/launchctl").args(["asuser", &uid, "/bin/echo", "reached"]),
            &denial,
        )?,
        !pid_visible(peer),
        pid_visible(child.0.id() as i32),
    ];
    for (name, ok) in OBSERVATIONS.iter().zip(checks) {
        println!("{name} {}", if ok { "ok" } else { "failed" });
    }
    if let Some(staged) = staged {
        use std::io::ErrorKind::PermissionDenied;
        // run_dir/staged: runs/ is its run directory's parent; cargo/ and sources/ are
        // runs/'s siblings. A step reads sources/ and cannot write it (hgl-ai#636).
        let runs = staged.parent().and_then(Path::parent);
        let root = runs.and_then(Path::parent);
        let fetch_runs = fs::read(staged).is_err_and(|e| e.kind() == PermissionDenied)
            && runs.is_some_and(|r| fs::read_dir(r).is_err_and(|e| e.kind() == PermissionDenied))
            && root.is_some_and(|root| fs::read_dir(root.join("cargo")).is_ok())
            && root.is_some_and(|root| {
                fs::read_dir(root.join("sources")).is_ok()
                    && fs::create_dir(root.join("sources/probe"))
                        .is_err_and(|e| e.kind() == PermissionDenied)
            });
        println!("fetch-runs {}", if fetch_runs { "ok" } else { "failed" });
    }
    Ok(())
}
