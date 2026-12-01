//! Side-effect-free GUI policy check and role-local canaries. The child prints
//! only fixed observations. Never forward keychain or launchd output.
use super::*;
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

pub fn verify(output: &[u8]) -> io::Result<()> {
    let mut lines = std::str::from_utf8(output)
        .map_err(|_| io::Error::other("invalid probe output"))?
        .lines();
    for name in OBSERVATIONS {
        if lines.next() != Some(format!("{name} ok").as_str()) {
            return Err(io::Error::other(format!("Seatbelt probe failed: {name}")));
        }
    }
    if lines.next().is_some() {
        return Err(io::Error::other("unexpected Seatbelt probe output"));
    }
    Ok(())
}

struct Sleeper(std::process::Child);
impl Sleeper {
    fn start() -> io::Result<Self> {
        Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(Self)
    }
}
impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// For the builder role, the node canary under this process's PATH, which
/// builder steps inherit.
pub fn require(role: Role) -> io::Result<Option<NodeCanary>> {
    use std::os::unix::fs::MetadataExt;
    if !cfg!(target_os = "macos") {
        return Err(io::Error::other("Seatbelt requires macOS"));
    }
    run(role, fs::metadata("/dev/console")?.uid(), None)
}

/// Invoked in the role account, outside the profile. A new canary, peer process
/// and scratch directory for every invocation, including after an OS update.
/// `step_path`: the PATH builder steps get (default: this process's own).
pub fn run(
    role: Role,
    console_uid: u32,
    step_path: Option<&OsStr>,
) -> io::Result<Option<NodeCanary>> {
    let home = service_home()?;
    let work = tempfile::tempdir_in(&home)?;
    let canary = tempfile::NamedTempFile::new_in(&home)?;
    fs::File::open(canary.path())?;
    let peer = Sleeper::start()?;
    #[cfg(target_os = "macos")]
    if !pid_visible(peer.0.id() as i32) {
        return Err(io::Error::other(
            "outside process canary is not visible before sandboxing",
        ));
    }
    let network = match role {
        Role::Seat => Network::Seat(4222),
        Role::BuilderStep => Network::Local,
    };
    let mut launch = Launch::new(
        role,
        network,
        Mode::MultiUser,
        work.path(),
        work.path(),
        work.path(),
        None,
    )?;
    let exe = launch.grant(&std::env::current_exe()?, false)?;
    let output = launch
        .command(exe)?
        .arg("seatbelt-observe")
        .arg(canary.path())
        .arg(home.join("Library/Keychains/login.keychain-db"))
        .arg(peer.0.id().to_string())
        .arg(console_uid.to_string())
        .current_dir(work.path())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    verify(&output.stdout)?;
    if !output.status.success() {
        return Err(io::Error::other("Seatbelt observer did not finish"));
    }
    if role != Role::BuilderStep {
        return Ok(None);
    }
    let path = step_path
        .map(OsStr::to_owned)
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    node_canary(&home, work.path(), &path).map(Some)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeCanary {
    Passed,
    NotFound,
}

impl NodeCanary {
    /// The probe's output line, which doctor matches.
    pub fn line(self) -> &'static str {
        match self {
            Self::Passed => "node canary passed",
            Self::NotFound => "node not found on the builder step PATH",
        }
    }
}

/// A builder step's stdout and stderr are a log file outside its grants. Run
/// `node --version` as a step would: the builder-step profile with no grant of
/// its own, `env -i` with the step PATH, output into a file outside the grants.
/// node aborts at startup when the profile hides that file's metadata
/// (hgl-ai#583).
pub(crate) fn node_canary(home: &Path, work: &Path, step_path: &OsStr) -> io::Result<NodeCanary> {
    if !on_path(step_path, "node") {
        return Ok(NodeCanary::NotFound);
    }
    let log = tempfile::NamedTempFile::new_in(home)?;
    let launch = Launch::builder_step(work, work, home, log.path())?;
    let status = canary_command(&launch, step_path)?
        .current_dir(work)
        .stdin(Stdio::null())
        .stdout(log.reopen()?)
        .stderr(log.reopen()?)
        .status()?;
    let mut head = [0u8; 2];
    let read = io::Read::read(&mut log.reopen()?, &mut head)?;
    canary_verdict(status.success(), &head[..read]).map(|()| NodeCanary::Passed)
}

/// Takes the launch by reference, so it cannot add a grant.
pub(crate) fn canary_command(launch: &Launch, step_path: &OsStr) -> io::Result<Command> {
    let mut cmd = launch.command("/usr/bin/env")?;
    cmd.arg("-i");
    let mut path = OsString::from("PATH=");
    path.push(step_path);
    cmd.arg(path);
    for (key, val) in &launch.env {
        let mut pair = key.clone();
        pair.push("=");
        pair.push(val);
        cmd.arg(pair);
    }
    cmd.args(["node", "--version"]);
    Ok(cmd)
}

pub(crate) fn on_path(step_path: &OsStr, program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(step_path)
        .filter(|dir| dir.is_absolute())
        .filter_map(|dir| fs::metadata(dir.join(program)).ok())
        .any(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

pub(crate) fn canary_verdict(success: bool, head: &[u8]) -> io::Result<()> {
    if success && head.first() == Some(&b'v') {
        Ok(())
    } else {
        Err(io::Error::other("Seatbelt probe failed: node"))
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
pub fn observe(canary: &Path, keychain: &Path, peer: i32, uid: u32) -> io::Result<()> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    fn denies_path(path: &Path) -> io::Result<bool> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: F_PATH requires one live NUL-terminated path.
        Ok(unsafe {
            sandbox_check(
                libc::getpid(),
                c"file-read-data".as_ptr(),
                0x40000001,
                path.as_ptr(),
            )
        } == 1)
    }
    fn denies_service(service: &CStr) -> bool {
        // SAFETY: F_GLOBAL_NAME takes one live NUL-terminated service name.
        unsafe {
            sandbox_check(
                libc::getpid(),
                c"mach-lookup".as_ptr(),
                0x40000002,
                service.as_ptr(),
            ) == 1
        }
    }
    fn denies_lsopen() -> bool {
        // SAFETY: lsopen takes no filter argument.
        unsafe { sandbox_check(libc::getpid(), c"lsopen".as_ptr(), 0x40000000) == 1 }
    }
    fn rejected(cmd: &mut Command, diagnostics: &[&str]) -> io::Result<bool> {
        let out = cmd.env("LC_ALL", "C").stdin(Stdio::null()).output()?;
        let err = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
        Ok(!out.status.success()
            && out.stdout.is_empty()
            && diagnostics.iter().any(|word| err.contains(word)))
    }

    let child = Sleeper::start()?;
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
        denies_path(canary)?
            && fs::File::open(canary).is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied),
        denies_lsopen() && denies_service(c"com.apple.coreservices.launchservicesd"),
        denies_path(keychain)?
            && denies_service(c"com.apple.secd")
            && denies_service(c"com.apple.securityd.xpc")
            && rejected(
                Command::new("/usr/bin/security")
                    .args(["find-generic-password", "-s", "Claude Code-credentials"])
                    .arg(keychain),
                &[
                    "not be found",
                    "not permitted",
                    "could not be found",
                    "does not exist",
                    "no such keychain",
                    "invalid keychain",
                ],
            )?,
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
    Ok(())
}
