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

/// The fetch profile's own observations, after [`OBSERVATIONS`]: the checkout cannot
/// be written, the fetch cache can (hgl-ai#555).
pub const FETCH_OBSERVATIONS: &[&str] = &["work-read-only", "cache-write"];

/// Every observation a probe of `role` prints, in order.
pub fn observations(role: Role) -> Vec<&'static str> {
    let mut all = OBSERVATIONS.to_vec();
    if role == Role::Fetch {
        all.extend(FETCH_OBSERVATIONS);
    }
    all
}

pub fn verify(output: &[u8], role: Role) -> io::Result<()> {
    let mut lines = std::str::from_utf8(output)
        .map_err(|_| io::Error::other("invalid probe output"))?
        .lines();
    for name in observations(role) {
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

pub fn require(role: Role) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !cfg!(target_os = "macos") {
        return Err(io::Error::other("Seatbelt requires macOS"));
    }
    run(role, fs::metadata("/dev/console")?.uid())
}

/// Invoked in the role account, outside the profile. A new canary, peer process
/// and scratch directory for every invocation, including after an OS update.
pub fn run(role: Role, console_uid: u32) -> io::Result<()> {
    let home = service_home()?;
    let work = tempfile::tempdir_in(&home)?;
    // The fetch's cache is apart from the checkout it only reads.
    let fetch_cache = tempfile::tempdir_in(&home)?;
    let cache = if role == Role::Fetch {
        fetch_cache.path()
    } else {
        work.path()
    };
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
        Role::Fetch => Network::Fetch,
    };
    let mut launch = Launch::new(
        role,
        network,
        Mode::MultiUser,
        work.path(),
        cache,
        cache,
        None,
    )?;
    let exe = launch.grant(&std::env::current_exe()?, false)?;
    let mut observer = launch.command(exe)?;
    observer
        .arg("seatbelt-observe")
        .arg(canary.path())
        .arg(home.join("Library/Keychains/login.keychain-db"))
        .arg(peer.0.id().to_string())
        .arg(console_uid.to_string());
    if role == Role::Fetch {
        observer.arg(work.path()).arg(cache);
    }
    let output = observer
        .current_dir(cache)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    verify(&output.stdout, role)?;
    if !output.status.success() {
        return Err(io::Error::other("Seatbelt observer did not finish"));
    }
    Ok(())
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
/// `fetch`: the fetch profile's checkout and cache, for [`FETCH_OBSERVATIONS`].
pub fn observe(
    canary: &Path,
    keychain: &Path,
    peer: i32,
    uid: u32,
    fetch: Option<(&Path, &Path)>,
) -> io::Result<()> {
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
    if let Some((work, cache)) = fetch {
        let denied = work.join("fetch-wrote-the-checkout");
        let work_read_only = fs::File::create(&denied)
            .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
            && fs::read_dir(work).is_ok();
        let allowed = cache.join("fetch-wrote-the-cache");
        let cache_write = fs::write(&allowed, b"").is_ok() && fs::remove_file(&allowed).is_ok();
        for (name, ok) in FETCH_OBSERVATIONS.iter().zip([work_read_only, cache_write]) {
            println!("{name} {}", if ok { "ok" } else { "failed" });
        }
    }
    Ok(())
}
