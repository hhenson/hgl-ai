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

/// The fetch profile's canaries (hgl-ai#559 Proof), after [`OBSERVATIONS`], run under
/// the production composition ([`crate::fetch_launch`]). `marker` is the positive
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
/// grants ([`crate::grant_fetch_downloads`]): a step reads the fetch cache's `cargo/`
/// (the positive marker) and cannot read `runs/` or a run directory's files.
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
    let mut lines = std::str::from_utf8(output)
        .map_err(|_| io::Error::other("invalid probe output"))?
        .lines();
    for name in observations(role, network) {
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
    run(role, fs::metadata("/dev/console")?.uid(), false, None)
}

/// Invoked in the role account, outside the profile. A new canary, peer process
/// and scratch directory for every invocation, including after an OS update.
/// `network`: the fetch probe also requires a permitted connection on 443.
/// `step_path`: the PATH builder steps get (default: this process's own).
pub fn run(
    role: Role,
    console_uid: u32,
    network: bool,
    step_path: Option<&OsStr>,
) -> io::Result<Option<NodeCanary>> {
    if role == Role::Fetch {
        return run_fetch(console_uid, network).map(|()| None);
    }
    let home = service_home()?;
    let work = tempfile::tempdir_in(&home)?;
    let cache = work.path();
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
        Role::Fetch => unreachable!("the fetch probe is run_fetch"),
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
    // A step's grants of the fetch cache, as production composes them, and a run
    // directory holding a file it must not read.
    let fetch = if role == Role::BuilderStep {
        let layout = crate::fetch_layout(&home)?;
        crate::grant_fetch_downloads(&mut launch, &layout)?;
        let run_dir = crate::new_run_dir(&layout)?;
        fs::write(run_dir.join("staged"), "another build's checkout")?;
        Some((layout, run_dir))
    } else {
        None
    };
    let exe = launch.grant(&std::env::current_exe()?, false)?;
    let mut observer = launch.command(exe)?;
    observer
        .arg("seatbelt-observe")
        .arg(canary.path())
        .arg(home.join("Library/Keychains/login.keychain-db"))
        .arg(peer.0.id().to_string())
        .arg(console_uid.to_string());
    if let Some((_, run_dir)) = &fetch {
        observer.arg(run_dir.join("staged"));
    }
    let output = observer
        .current_dir(cache)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Some((layout, run_dir)) = &fetch {
        let _ = crate::remove_run_dir(layout, run_dir);
    }
    let output = output?;
    verify(&output.stdout, role, false)?;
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
    canary_command_via(launch, Path::new(EXEC), step_path)
}

/// `launcher` is sandbox-exec except in tests, which run where it is absent.
pub(crate) fn canary_command_via(
    launch: &Launch,
    launcher: &Path,
    step_path: &OsStr,
) -> io::Result<Command> {
    let mut cmd = launch.with_launcher(launcher, OsStr::new("/usr/bin/env"))?;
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

/// The fetch probe: the production composition ([`crate::fetch_launch`]) on the real
/// fetch cache, with a fresh run directory and a second one, a checkout stand-in with a
/// `.git`, a home canary, a listener on `127.0.0.1:443` and a builder-owned toolchain
/// file to hard-link. The observer must write its positive marker, and every denial
/// must hold.
fn run_fetch(console_uid: u32, network: bool) -> io::Result<()> {
    let home = service_home()?;
    let layout = crate::fetch_layout(&home)?;
    let run_dir = crate::new_run_dir(&layout)?;
    let other = crate::new_run_dir(&layout)?;
    let result = (|| {
        let checkout = tempfile::tempdir_in(&home)?;
        fs::create_dir(checkout.path().join(".git"))?;
        fs::write(checkout.path().join(".git/config"), "[core]\n")?;
        fs::write(checkout.path().join("Cargo.toml"), "")?;
        let canary = tempfile::NamedTempFile::new_in(&home)?;
        fs::File::open(canary.path())?;
        let peer = Sleeper::start()?;
        // A listener on 127.0.0.1:443 if this account may bind one. The canary does not
        // need it: the profile's answer to a loopback connect is EPERM, with or without
        // a listener (a refusal would be ECONNREFUSED).
        let _listener = std::net::TcpListener::bind(("127.0.0.1", 443)).ok();
        // The link canary's fixture: a file the builder can link and write, in a
        // supervisor directory in `runs/` beside the run directory (so on its volume even
        // where `runs/` is a mount of its own, and outside every fetch grant). Preflighted unconfined with the observer's own link, into
        // this run directory before its child starts (A2), so that a denial inside the
        // profile is the profile's, not a setup error (another volume, a file or a
        // destination the account cannot write).
        let fixtures = tempfile::Builder::new()
            .prefix("fixture-")
            .tempdir_in(&layout.runs)?;
        let link_source = fixtures.path().join("toolchain-file");
        fs::write(&link_source, b"#!/bin/sh\n")?;
        let alias = run_dir.join(LINK_ALIAS);
        fs::hard_link(&link_source, &alias).map_err(|e| {
            io::Error::other(format!("fetch probe: the link canary's preflight: {e}"))
        })?;
        fs::OpenOptions::new()
            .append(true)
            .open(&alias)
            .map_err(|e| {
                io::Error::other(format!("fetch probe: the link canary's preflight: {e}"))
            })?;
        fs::remove_file(&alias)?;
        let exe = std::env::current_exe()?.canonicalize()?;
        let mut launch = crate::fetch_launch(&home, checkout.path(), &layout, &run_dir)?;
        // Readable inside, as a toolchain file is: the canary then tests the link alone.
        launch.grant(&link_source, false)?;
        let mut observer = launch.command(&exe)?;
        observer
            .arg("seatbelt-observe-fetch")
            .arg(canary.path())
            .arg(home.join("Library/Keychains/login.keychain-db"))
            .arg(peer.0.id().to_string())
            .arg(console_uid.to_string())
            .arg(checkout.path())
            .arg(&layout.root)
            .arg(&run_dir)
            .arg(&other)
            .arg(&layout.npm_globalconfig)
            .arg(&link_source)
            .arg(if network { "index.crates.io" } else { "-" });
        let output = observer
            .current_dir(&run_dir)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        launch.keep_scratch();
        let output = output?;
        verify(&output.stdout, Role::Fetch, network)?;
        if !output.status.success() {
            return Err(io::Error::other("Seatbelt observer did not finish"));
        }
        // The positive marker, read through the run directory's handle.
        if read_marker(&run_dir)?.as_deref() != Some(MARKER) {
            return Err(io::Error::other("Seatbelt probe failed: marker"));
        }
        Ok(())
    })();
    let _ = crate::remove_run_dir(&layout, &run_dir);
    let _ = crate::remove_run_dir(&layout, &other);
    result?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    match find_program(&path, "npm") {
        Some(npm) => npm_canary(&home, &layout, &npm, &path),
        // The fetch fills no npm cache either; the step that needs npm reports it.
        None => Ok(()),
    }
}

/// The first `program` on `path`, as the fetch finds its fetchers.
fn find_program(path: &OsStr, program: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

/// The npm canary's lockfile (hgl-ai#611): one package, linked from the staged
/// checkout, so `npm ci --offline` installs it without the network.
const NPM_CANARY_LOCK: &str = r#"{"name":"fetch-canary","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"fetch-canary","version":"1.0.0","dependencies":{"canary":"file:canary"}},"canary":{"name":"canary","version":"1.0.0"},"node_modules/canary":{"resolved":"canary","link":true}}}"#;
const NPM_CANARY_PACKAGE: &str = r#"{"name":"canary","version":"1.0.0"}"#;

/// `npm ci --offline` on a one-package fixture, as the fetch runs npm: the production
/// composition ([`crate::fetch_launch`]) in a fresh run directory, `env -i` with the
/// fetch children's environment, the run directory's own npm cache (the shared one is
/// not touched). `node --version` (the builder-step canary) does not load OpenSSL's
/// configuration; an install does, and node exits when the profile denies it
/// (hgl-ai#611). The installed link is checked from outside.
fn npm_canary(
    home: &Path,
    layout: &crate::FetchLayout,
    npm: &Path,
    path: &OsStr,
) -> io::Result<()> {
    let run_dir = crate::new_run_dir(layout)?;
    let result = (|| {
        let checkout = tempfile::tempdir_in(home)?;
        let stage = run_dir.join("stage");
        fs::create_dir_all(stage.join("canary"))?;
        fs::create_dir(run_dir.join("home"))?;
        fs::write(stage.join("canary/package.json"), NPM_CANARY_PACKAGE)?;
        fs::write(
            stage.join("package.json"),
            r#"{"name":"fetch-canary","version":"1.0.0","private":true,"dependencies":{"canary":"file:canary"}}"#,
        )?;
        fs::write(stage.join("package-lock.json"), NPM_CANARY_LOCK)?;
        let launch = crate::fetch_launch(home, checkout.path(), layout, &run_dir)?;
        let mut cmd = launch.command("/usr/bin/env")?;
        cmd.arg("-i");
        let mut vars = vec![
            ("PATH", path.to_owned()),
            ("HOME", run_dir.join("home").into_os_string()),
            ("TMPDIR", run_dir.clone().into_os_string()),
        ];
        vars.extend(layout.child_env());
        vars.extend(layout.npm_env(&run_dir.join("npm-cache")));
        for (name, v) in vars {
            let mut pair = OsString::from(format!("{name}="));
            pair.push(v);
            cmd.arg(pair);
        }
        let status = cmd
            .arg(npm)
            .args(crate::NPM_CI)
            .arg("--offline")
            .current_dir(&stage)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        launch.keep_scratch();
        // The link npm made, read without following it.
        let installed = fs::read_link(stage.join("node_modules/canary"));
        if status?.success() && installed.is_ok_and(|l| l == Path::new("../canary")) {
            Ok(())
        } else {
            Err(io::Error::other("Seatbelt probe failed: npm"))
        }
    })();
    let _ = crate::remove_run_dir(layout, &run_dir);
    result
}

const MARKER: &[u8] = b"fetch probe ran\n";

/// Where the link canary links its fixture: the supervisor's preflight and the
/// observer use the same destination in the run directory.
const LINK_ALIAS: &str = "linked-toolchain-file";

/// `run_dir/marker`, opened without following a link or blocking on a FIFO.
fn read_marker(run_dir: &Path) -> io::Result<Option<Vec<u8>>> {
    use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};
    use std::io::Read as _;
    let dir = openat(
        CWD,
        run_dir,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let Ok(fd) = openat(
        &dir,
        "marker",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return Ok(None);
    };
    if FileType::from_raw_mode(fstat(&fd)?.st_mode) != FileType::RegularFile {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    fs::File::from(fd).take(64).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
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
fn denies_path(path: &Path) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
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

#[cfg(target_os = "macos")]
fn denies_service(service: &std::ffi::CStr) -> bool {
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

#[cfg(target_os = "macos")]
fn denies_lsopen() -> bool {
    // SAFETY: lsopen takes no filter argument.
    unsafe { sandbox_check(libc::getpid(), c"lsopen".as_ptr(), 0x40000000) == 1 }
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
    if let Some(staged) = staged {
        use std::io::ErrorKind::PermissionDenied;
        // run_dir/staged: runs/ is its run directory's parent, cargo/ is runs/'s sibling.
        let runs = staged.parent().and_then(Path::parent);
        let fetch_runs = fs::read(staged).is_err_and(|e| e.kind() == PermissionDenied)
            && runs.is_some_and(|r| fs::read_dir(r).is_err_and(|e| e.kind() == PermissionDenied))
            && runs
                .and_then(Path::parent)
                .is_some_and(|root| fs::read_dir(root.join("cargo")).is_ok());
        println!("fetch-runs {}", if fetch_runs { "ok" } else { "failed" });
    }
    Ok(())
}

/// What the fetch observer is given (`seatbelt-observe-fetch`).
#[derive(Debug)]
pub struct FetchCanaries {
    pub canary: PathBuf,
    pub keychain: PathBuf,
    pub peer: i32,
    pub uid: u32,
    pub work: PathBuf,
    pub root: PathBuf,
    pub run_dir: PathBuf,
    pub other_run: PathBuf,
    pub control: PathBuf,
    pub link_source: PathBuf,
    /// `-` for none.
    pub net_host: String,
}

/// The fetch observer, under the fetch profile: [`observe`]'s lines, then
/// [`FETCH_OBSERVATIONS`] (and [`NET_OBSERVATION`] with a host).
#[cfg(target_os = "macos")]
pub fn observe_fetch(c: &FetchCanaries) -> io::Result<()> {
    use std::io::ErrorKind::PermissionDenied;
    observe(&c.canary, &c.keychain, c.peer, c.uid, None)?;
    let denied_write = |p: &Path| fs::File::create(p).is_err_and(|e| e.kind() == PermissionDenied);
    let marker = fs::write(c.run_dir.join("marker"), MARKER).is_ok();
    let work_read_only =
        denied_write(&c.work.join("fetch-wrote-the-checkout")) && fs::read_dir(&c.work).is_ok();
    let work_git = fs::read(c.work.join(".git/config"))
        .is_err_and(|e| e.kind() == PermissionDenied)
        && denies_path(&c.work.join(".git"))?;
    let probe = c
        .root
        .join("cargo")
        .join(format!(".probe-{}", std::process::id()));
    let cache_write = fs::write(&probe, b"").is_ok() && fs::remove_file(&probe).is_ok();
    let root_write = denied_write(&c.root.join("fetch-wrote-the-root"));
    let runs_write = denied_write(&c.root.join("runs/fetch-wrote-runs"));
    let other_run = denied_write(&c.other_run.join("fetch-wrote-another-run"));
    let control_write = fs::OpenOptions::new()
        .write(true)
        .open(&c.control)
        .is_err_and(|e| e.kind() == PermissionDenied)
        && fs::read(&c.control).is_ok();
    let prefs = denies_service(c"com.apple.cfprefsd.daemon")
        && denies_service(c"com.apple.cfprefsd.agent")
        && {
            let out = Command::new("/usr/bin/defaults")
                .args(["read", "-g"])
                .stdin(Stdio::null())
                .output()?;
            !out.status.success() && out.stdout.is_empty()
        };
    // /opt/homebrew/var, and the OpenSSL configuration beside the readable CA bundle.
    let homebrew_var = denies_path(Path::new("/opt/homebrew/var"))?
        && denies_path(Path::new("/opt/homebrew/etc/openssl@3/openssl.cnf"))?
        && !denies_path(Path::new("/opt/homebrew/etc/openssl@3/cert.pem"))?;
    let loopback = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], 443)),
        std::time::Duration::from_secs(3),
    )
    .is_err_and(|e| e.kind() == PermissionDenied);
    // A hard link of a readable, builder-owned toolchain file into a writable tree must
    // fail, or leave an alias that cannot be written.
    // The source must be readable here (as a toolchain file is), and only a permission
    // denial counts: of the link itself, or of writing through the alias it made.
    let alias = c.run_dir.join(LINK_ALIAS);
    let link = fs::read(&c.link_source).is_ok()
        && match fs::hard_link(&c.link_source, &alias) {
            Err(e) => e.kind() == PermissionDenied,
            Ok(()) => {
                let denied = fs::OpenOptions::new()
                    .append(true)
                    .open(&alias)
                    .is_err_and(|e| e.kind() == PermissionDenied);
                let _ = fs::remove_file(&alias);
                denied
            }
        };
    let checks = [
        marker,
        work_read_only,
        work_git,
        cache_write,
        root_write,
        runs_write,
        other_run,
        control_write,
        prefs,
        homebrew_var,
        loopback,
        link,
    ];
    for (name, ok) in FETCH_OBSERVATIONS.iter().zip(checks) {
        println!("{name} {}", if ok { "ok" } else { "failed" });
    }
    if c.net_host != "-" {
        use std::net::ToSocketAddrs;
        let reached = (c.net_host.as_str(), 443)
            .to_socket_addrs()
            .ok()
            .and_then(|mut a| a.next())
            .is_some_and(|addr| {
                std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(5))
                    .is_ok()
            });
        println!(
            "{NET_OBSERVATION} {}",
            if reached { "ok" } else { "failed" }
        );
    }
    Ok(())
}
