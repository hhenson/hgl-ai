//! Side-effect-free GUI policy check and role-local canaries. The child prints
//! only fixed observations. Never forward keychain or launchd output.
use super::*;
use crate::fetch_env::{Outcome, bounded_output, wait_bounded};
use std::process::Stdio;
use std::time::{Duration, Instant};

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

/// A recipe source's children (hgl-ai#636), each under the production composition
/// ([`crate::source_launch`]): the observer is confined and writes its run directory
/// (the positive marker). It cannot read the checkout or the fetch cache's `cargo/`,
/// cannot write `sources/`, and cannot connect to or listen on loopback. Without
/// network (the listing and extraction), [`SOURCE_OFFLINE`]: no host is reachable.
pub const SOURCE_OBSERVATIONS: &[&str] = &[
    "sandbox",
    "marker",
    "checkout",
    "fetch-cache",
    "loopback",
    "bind",
];
pub const SOURCE_OFFLINE: &str = "offline";

/// The lines a source observer prints, in order.
pub fn source_observations(network: bool) -> Vec<&'static str> {
    let mut all = SOURCE_OBSERVATIONS.to_vec();
    if !network {
        all.push(SOURCE_OFFLINE);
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

/// What a probe found beyond its verdict.
#[derive(Debug, Default)]
pub struct Probed {
    /// The builder-step role: the node canary.
    pub node: Option<NodeCanary>,
    /// The fetch role: each tool canary skipped, as a [`SKIPPED`] line.
    pub skipped: Vec<String>,
}

/// For the builder role, the node canary under this process's PATH, which
/// builder steps inherit; for the fetch role, the tool canaries under it, which the
/// fetch inherits.
pub fn require(role: Role) -> io::Result<Probed> {
    require_on(role, None)
}

/// [`require`] on a builder lane's own roots (docs/build.md BUILD-19): the fetch probe
/// uses the lane's fetch cache and rustup home, as its fetches do.
pub fn require_on(role: Role, roots: Option<&crate::StepRoots>) -> io::Result<Probed> {
    require_with(
        role,
        &FetchProbe {
            roots,
            ..FetchProbe::default()
        },
    )
}

/// What a fetch probe checks against (docs/build.md BUILD-19): a builder lane's own
/// roots, else the account's; the `hgl-ai` its observer runs as (`seatbelt-observe-fetch`),
/// else this process's own, as the builder service is (a test binary is not `hgl-ai`);
/// and whether the builder builds no Rust (`[builder] rust = false`), whose own rustup
/// home is left without a default, so the Cargo canary is skipped, named.
#[derive(Debug, Default, Clone, Copy)]
pub struct FetchProbe<'a> {
    pub roots: Option<&'a crate::StepRoots>,
    pub observer: Option<&'a Path>,
    pub no_rust: bool,
    pub config: Option<&'a hgl_ai_config::Config>,
}

impl FetchProbe<'_> {
    fn registry_target(&self, online: bool) -> &str {
        if online {
            &self.egress().registry_probe_host
        } else {
            "-"
        }
    }

    fn egress(&self) -> &hgl_ai_config::network::Egress {
        self.config
            .map(|c| &c.egress)
            .unwrap_or(&hgl_ai_config::network::DEFAULTS.egress)
    }
}

/// [`require_on`] with what [`FetchProbe`] says.
pub fn require_with(role: Role, probe: &FetchProbe) -> io::Result<Probed> {
    use std::os::unix::fs::MetadataExt;
    if !cfg!(target_os = "macos") {
        return Err(io::Error::other("Seatbelt requires macOS"));
    }
    run_on(
        role,
        fs::metadata("/dev/console")?.uid(),
        false,
        None,
        probe,
    )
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
) -> io::Result<Probed> {
    run_on(
        role,
        console_uid,
        network,
        step_path,
        &FetchProbe::default(),
    )
}

/// [`run`] with what [`FetchProbe`] says (the fetch role reads it).
pub fn run_on(
    role: Role,
    console_uid: u32,
    network: bool,
    step_path: Option<&OsStr>,
    probe: &FetchProbe,
) -> io::Result<Probed> {
    if role == Role::Fetch {
        return run_fetch(console_uid, network, step_path, probe).map(|skipped| Probed {
            node: None,
            skipped,
        });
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
    let proxy_port = probe.egress().proxy_port.get();
    let network = match role {
        Role::Seat => Network::seat(
            probe
                .config
                .map(|c| &c.hub)
                .unwrap_or(&hgl_ai_config::Hub::default()),
        )?,
        Role::BuilderStep => Network::Local(proxy_port),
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
        return Ok(Probed::default());
    }
    let path = step_path
        .map(OsStr::to_owned)
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    node_canary(&home, work.path(), &path, proxy_port).map(|n| Probed {
        node: Some(n),
        skipped: Vec::new(),
    })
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
pub(crate) fn node_canary(
    home: &Path,
    work: &Path,
    step_path: &OsStr,
    proxy_port: u16,
) -> io::Result<NodeCanary> {
    if !on_path(step_path, "node") {
        return Ok(NodeCanary::NotFound);
    }
    let log = tempfile::NamedTempFile::new_in(home)?;
    let launch = Launch::builder_step(work, work, home, log.path(), proxy_port)?;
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
/// `.git`, a home canary, a loopback HTTPS listener and a builder-owned toolchain
/// file to hard-link. The observer must write its positive marker, and every denial
/// must hold.
fn run_fetch(
    console_uid: u32,
    network: bool,
    path: Option<&OsStr>,
    probe: &FetchProbe,
) -> io::Result<Vec<String>> {
    let FetchProbe {
        roots,
        observer,
        no_rust,
        ..
    } = *probe;
    let deadline = Instant::now() + FETCH_DEADLINE;
    let home = service_home()?;
    // The lane's fetch cache and rustup home where given (BUILD-19), else the account's.
    let layout = match roots {
        Some(r) => crate::fetch_layout_at(&r.fetch)?,
        None => crate::fetch_layout(&home)?,
    };
    let rustup_home = match roots {
        Some(r) => r.rustup_home.clone(),
        None => crate::fetch_env::rustup_home(&home),
    };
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
        // A loopback HTTPS listener if this account may bind one. The canary does not
        // need it: the profile's answer to a loopback connect is EPERM, with or without
        // a listener (a refusal would be ECONNREFUSED).
        let _listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 443)).ok();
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
        let exe = match observer {
            Some(exe) => exe.canonicalize()?,
            None => std::env::current_exe()?.canonicalize()?,
        };
        let rustup_home = rustup_home.clone();
        let mut launch = crate::fetch_launch(
            &home,
            checkout.path(),
            &layout,
            &run_dir,
            rustup_home.as_deref(),
        )?;
        // Readable inside, as a toolchain file is: the canary then tests the link alone.
        launch.grant(&link_source, false)?;
        let mut observer = fetch_observer(&mut launch, &exe)?;
        observer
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
            .arg(probe.registry_target(network));
        let limit = check_limit(deadline, Instant::now(), REGISTRY_LIMIT)
            .ok_or_else(|| failed("observer", Outcome::TimedOut))?;
        let output = bounded_output(
            observer
                .current_dir(&run_dir)
                .stdin(Stdio::null())
                .stderr(Stdio::null()),
            limit,
        );
        launch.keep_scratch();
        let (outcome, stdout) = output?;
        if outcome == Outcome::TimedOut {
            return Err(failed("observer", outcome));
        }
        verify(&stdout, Role::Fetch, network)?;
        if outcome != Outcome::Passed {
            return Err(io::Error::other("Seatbelt observer did not finish"));
        }
        // The positive marker, read through the run directory's handle.
        if read_marker(&run_dir)?.as_deref() != Some(MARKER) {
            return Err(failed("marker", Outcome::Failed));
        }
        // A recipe source's two profiles (hgl-ai#636): the extraction, then the download.
        for network in [false, true] {
            run_source(&layout, checkout.path(), &exe, network, deadline)?;
        }
        Ok(())
    })();
    let _ = crate::remove_run_dir(&layout, &run_dir);
    let _ = crate::remove_run_dir(&layout, &other);
    result?;
    let path = path
        .map(OsStr::to_owned)
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    tool_canaries(
        &home,
        &layout,
        rustup_home,
        !no_rust,
        network,
        &path,
        deadline,
    )
}

/// The fetch probe's observer: `exe` (`hgl-ai`) granted read in `launch`, whose fetch
/// profile grants only this process's own executable (hgl-ai#778 r3 7223), as
/// `seatbelt-observe-fetch`.
pub(crate) fn fetch_observer(launch: &mut crate::Launch, exe: &Path) -> io::Result<Command> {
    fetch_observer_via(launch, Path::new(crate::EXEC), exe)
}

/// [`fetch_observer`] under the Seatbelt `launcher`.
pub(crate) fn fetch_observer_via(
    launch: &mut crate::Launch,
    launcher: &Path,
    exe: &Path,
) -> io::Result<Command> {
    let exe = launch.grant(exe, false)?;
    let mut observer = launch.with_launcher(launcher, exe.as_os_str())?;
    observer.arg("seatbelt-observe-fetch");
    Ok(observer)
}

/// One source observer under [`crate::source_launch`] in a fresh run directory, with
/// the fetch probe's checkout stand-in as the checkout it must not read.
fn run_source(
    layout: &crate::FetchLayout,
    checkout: &Path,
    exe: &Path,
    network: bool,
    deadline: Instant,
) -> io::Result<()> {
    let run = crate::new_run_dir(layout)?;
    let result = (|| {
        let mut launch = crate::source_launch(&run, network)?;
        let exe = launch.grant(exe, false)?;
        let mut observer = launch.command(&exe)?;
        observer
            .arg("seatbelt-observe-source")
            .arg(&run)
            .arg(checkout)
            .arg(&layout.root)
            .arg(if network { "download" } else { "extract" });
        let limit = check_limit(deadline, Instant::now(), REGISTRY_LIMIT)
            .ok_or_else(|| failed("source observer", Outcome::TimedOut))?;
        let output = bounded_output(
            observer
                .current_dir(&run)
                .stdin(Stdio::null())
                .stderr(Stdio::null()),
            limit,
        );
        launch.keep_scratch();
        let (outcome, stdout) = output?;
        if outcome == Outcome::TimedOut {
            return Err(failed("source observer", outcome));
        }
        verify_names(&stdout, &source_observations(network), "source ")?;
        if outcome != Outcome::Passed {
            return Err(io::Error::other("Seatbelt source observer did not finish"));
        }
        if read_marker(&run)?.as_deref() != Some(MARKER) {
            return Err(failed("source marker", Outcome::Failed));
        }
        Ok(())
    })();
    let _ = crate::remove_run_dir(layout, &run);
    result
}

/// What a source observer is given (`seatbelt-observe-source`).
#[derive(Debug)]
pub struct SourceCanaries {
    pub run_dir: PathBuf,
    /// A checkout stand-in with a `Cargo.toml`, which the observer must not read.
    pub checkout: PathBuf,
    /// The fetch cache's root.
    pub fetch_root: PathBuf,
    /// The download's profile; else the extraction's.
    pub network: bool,
}

/// The source observer, under a source profile: [`source_observations`]' lines.
#[cfg(target_os = "macos")]
pub fn observe_source(c: &SourceCanaries) -> io::Result<()> {
    use std::io::ErrorKind::PermissionDenied;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    fn denied<T>(r: io::Result<T>) -> bool {
        r.is_err_and(|e| e.kind() == PermissionDenied)
    }
    let connect = |addr: [u8; 4]| {
        TcpStream::connect_timeout(&SocketAddr::from((addr, 443)), Duration::from_secs(3))
    };
    let marker = fs::write(c.run_dir.join("marker"), MARKER).is_ok();
    let checkout =
        denied(fs::read(c.checkout.join("Cargo.toml"))) && denied(fs::read_dir(&c.checkout));
    let fetch_cache = denied(fs::read_dir(c.fetch_root.join("cargo")))
        && denied(fs::File::create(c.fetch_root.join("sources/source-probe")));
    let loopback = denied(connect([127, 0, 0, 1]));
    let bind = denied(TcpListener::bind((
        std::net::Ipv4Addr::new(127, 0, 0, 1),
        0,
    )));
    let mut checks = vec![
        is_confined()?,
        marker,
        checkout,
        fetch_cache,
        loopback,
        bind,
    ];
    if !c.network {
        // TEST-NET-1: never routed; only the profile answers with a permission denial.
        checks.push(denied(connect([192, 0, 2, 1])));
    }
    for (name, ok) in source_observations(c.network).iter().zip(checks) {
        println!("{name} {}", if ok { "ok" } else { "failed" });
    }
    Ok(())
}

/// The start of a skipped tool canary's line; doctor and the builder report each.
pub const SKIPPED: &str = "fetch canary skipped:";

/// The npm canary's fixture (hgl-ai#611): one package, linked from the staged
/// checkout, so `npm ci --offline` installs it without the network.
const NPM_PACKAGE: &str = r#"{"name":"fetch-canary","version":"1.0.0","private":true,"dependencies":{"canary":"file:canary"}}"#;
const NPM_LOCK: &str = r#"{"name":"fetch-canary","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"fetch-canary","version":"1.0.0","dependencies":{"canary":"file:canary"}},"canary":{"name":"canary","version":"1.0.0"},"node_modules/canary":{"resolved":"canary","link":true}}}"#;
const NPM_CANARY: &str = r#"{"name":"canary","version":"1.0.0"}"#;
/// The Cargo canary's fixture: one package without dependencies, locked.
const CARGO_TOML: &str =
    "[package]\nname = \"fetch-canary\"\nversion = \"0.0.0\"\nedition = \"2021\"\n";
const CARGO_LOCK: &str =
    "version = 4\n\n[[package]]\nname = \"fetch-canary\"\nversion = \"0.0.0\"\n";
/// node loads OpenSSL, its configuration included, and uses it.
const NODE_CRYPTO: &str = "require('crypto').createHash('sha256').update('x').digest('hex')";

/// The fetch probe's whole run, the observer and every tool canary (hgl-ai#617): doctor
/// waits this long and [`PROBE_SETUP`] more for it. A canary has its own limit too,
/// [`CHECK_LIMIT`] or [`REGISTRY_LIMIT`], cut to what remains of this.
pub const FETCH_DEADLINE: Duration = Duration::from_secs(180);
/// What the fetch probe spends outside its deadline: the account's setup and cleanup.
pub const PROBE_SETUP: Duration = Duration::from_secs(20);
/// A local canary's limit.
const CHECK_LIMIT: Duration = Duration::from_secs(30);
/// A registry request's limit (doctor), and the observer's, which connects on 443.
const REGISTRY_LIMIT: Duration = Duration::from_secs(60);

/// The time a canary may take: its own `limit`, cut to what remains before `deadline`;
/// none when nothing remains.
fn check_limit(deadline: Instant, now: Instant, limit: Duration) -> Option<Duration> {
    Some(deadline.checked_duration_since(now)?.min(limit)).filter(|d| !d.is_zero())
}

/// The error naming a failed canary, which doctor reports by name.
fn failed(name: &str, outcome: Outcome) -> io::Error {
    match outcome {
        Outcome::TimedOut => io::Error::other(format!("{FAILED} {name} timed out")),
        _ => io::Error::other(format!("{FAILED} {name}")),
    }
}

/// The start of a failed canary's error; the canary's name follows.
pub const FAILED: &str = "Seatbelt probe failed:";

/// The real fetchers under the production composition ([`crate::fetch_launch`]) and
/// environment ([`crate::fetch_env`]), in a fresh run directory with its own Cargo home
/// and npm cache (the shared ones are not touched) (hgl-ai#611). Cargo: the rustup
/// resolution, `cargo --version`, `rustc --version`, and `cargo fetch --offline` on a
/// fixture. npm: `node` using crypto and the CA bundle, `npm --version`, and
/// `npm ci --offline` on a fixture. The CA bundle children get is read. With `network`
/// (doctor), a registry request on 443 for each. A tool not on `PATH` is skipped, and
/// the returned lines say so; a failure names the canary. `path` is the fetch's `PATH`.
/// Every canary ends by `deadline`.
fn tool_canaries(
    home: &Path,
    layout: &crate::FetchLayout,
    rustup_home: Option<PathBuf>,
    builds_rust: bool,
    network: bool,
    path: &OsStr,
    deadline: Instant,
) -> io::Result<Vec<String>> {
    use crate::fetch_env;
    let tool = |name: &str| fetch_env::find_on_path(path, name);
    let run_dir = crate::new_run_dir(layout)?;
    let result = (|| {
        let checkout = tempfile::tempdir_in(home)?;
        fs::create_dir(run_dir.join("home"))?;
        fs::create_dir_all(run_dir.join("cargo/src"))?;
        fs::write(run_dir.join("cargo/Cargo.toml"), CARGO_TOML)?;
        fs::write(run_dir.join("cargo/Cargo.lock"), CARGO_LOCK)?;
        fs::write(run_dir.join("cargo/src/lib.rs"), "")?;
        let stage = run_dir.join("stage");
        fs::create_dir_all(stage.join("canary"))?;
        fs::write(stage.join("package.json"), NPM_PACKAGE)?;
        fs::write(stage.join("package-lock.json"), NPM_LOCK)?;
        fs::write(stage.join("canary/package.json"), NPM_CANARY)?;
        // One rustup home for the grant and Cargo's environment (hgl-ai#617).
        // A builder that builds no Rust has no default in its own rustup home: no Cargo.
        let cargo = tool("cargo").filter(|_| builds_rust);
        let rust = match &cargo {
            // Bounded by what remains of the deadline; none left, rustup is not run.
            Some(cargo) => {
                let limit = check_limit(deadline, Instant::now(), CHECK_LIMIT).unwrap_or_default();
                fetch_env::resolve_rust(home, rustup_home, cargo, path, &layout.root, limit)
                    .map_err(|e| match e {
                        fetch_env::ResolveError::TimedOut => failed("rustup", Outcome::TimedOut),
                        e => io::Error::other(format!("{FAILED} cargo: {e}")),
                    })?
            }
            None => fetch_env::Rust {
                rustup_home,
                toolchain: None,
            },
        };
        let launch = crate::fetch_launch(
            home,
            checkout.path(),
            layout,
            &run_dir,
            rust.rustup_home.as_deref(),
        )?;
        let checked = (|| {
            let check = |name: &str,
                         program: &Path,
                         cwd: &Path,
                         vars: &[(&str, OsString)],
                         args: &[&OsStr]| {
                let limit = if name.ends_with("-registry") {
                    REGISTRY_LIMIT
                } else {
                    CHECK_LIMIT
                };
                let limit = check_limit(deadline, Instant::now(), limit)
                    .ok_or_else(|| failed(name, Outcome::TimedOut))?;
                let mut cmd = fetch_env::command(program, cwd, vars);
                cmd.args(args);
                let mut wrapped = launch.wrap(&cmd)?;
                wrapped
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                match bounded_status(&mut wrapped, limit)? {
                    Outcome::Passed => Ok(()),
                    outcome => Err(failed(name, outcome)),
                }
            };
            let os = |s: &'static str| OsStr::new(s);
            let mut skipped = Vec::new();
            // The PATH the fetch gets (doctor: the loaded builder job's).
            let mut base = fetch_env::base(&run_dir);
            base.push(("PATH", path.to_owned()));
            check(
                "ca-bundle",
                Path::new("/bin/cat"),
                &run_dir,
                &base,
                &[fetch_env::ca_bundle().as_os_str()],
            )?;
            match cargo {
                Some(cargo) => {
                    let mut vars = base.clone();
                    vars.extend(fetch_env::cargo(&run_dir.join("cargo-home"), &rust));
                    check("cargo", &cargo, &run_dir, &vars, &[os("--version")])?;
                    match tool("rustc") {
                        Some(rustc) => check("rustc", &rustc, &run_dir, &vars, &[os("--version")])?,
                        None => skipped.push(format!("{SKIPPED} rustc not on PATH")),
                    }
                    let manifest = run_dir.join("cargo/Cargo.toml");
                    let fetch = [
                        os("fetch"),
                        os("--locked"),
                        os("--offline"),
                        os("--manifest-path"),
                        manifest.as_os_str(),
                    ];
                    check("cargo-fetch", &cargo, &run_dir, &vars, &fetch)?;
                    if network {
                        let search = [os("search"), os("--limit"), os("1"), os("serde")];
                        check("cargo-registry", &cargo, &run_dir, &vars, &search)?;
                    }
                }
                None if !builds_rust => skipped.push(format!(
                    "{SKIPPED} cargo: this builder builds no Rust ([builder] rust = false)"
                )),
                None => skipped.push(format!("{SKIPPED} cargo not on PATH")),
            }
            match tool("npm") {
                Some(npm) => {
                    let mut vars = base.clone();
                    vars.extend(fetch_env::npm(
                        &run_dir.join("npm-cache"),
                        &layout.npm_globalconfig,
                    ));
                    match tool("node") {
                        Some(node) => {
                            check("node", &node, &run_dir, &vars, &[os("-e"), os(NODE_CRYPTO)])?;
                            let ca = [os("-e"), os(fetch_env::NODE_CA_CHECK)];
                            check("node-ca-bundle", &node, &run_dir, &vars, &ca)?;
                        }
                        None => skipped.push(format!("{SKIPPED} node not on PATH")),
                    }
                    check("npm", &npm, &run_dir, &vars, &[os("--version")])?;
                    let mut ci: Vec<&OsStr> = fetch_env::NPM_CI.iter().map(OsStr::new).collect();
                    ci.push(os("--offline"));
                    check("npm-ci", &npm, &stage, &vars, &ci)?;
                    // The link npm made, read without following it.
                    if fs::read_link(stage.join("node_modules/canary"))
                        .map_or(true, |l| l != Path::new("../canary"))
                    {
                        return Err(failed("npm-ci", Outcome::Failed));
                    }
                    if network {
                        check("npm-registry", &npm, &run_dir, &vars, &[os("ping")])?;
                    }
                }
                None => skipped.push(format!("{SKIPPED} npm not on PATH")),
            }
            Ok(skipped)
        })();
        launch.keep_scratch();
        checked
    })();
    let _ = crate::remove_run_dir(layout, &run_dir);
    result
}

/// Run `cmd` at most `limit`.
fn bounded_status(cmd: &mut Command, limit: Duration) -> io::Result<Outcome> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    wait_bounded(&mut cmd.spawn()?, limit)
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
    // Whatever the OpenSSL version (hgl-ai#611), and rustup's fallback settings; the CA
    // bundle children get stays readable.
    let mut homebrew_var = denies_path(Path::new("/opt/homebrew/var"))?
        && denies_path(Path::new("/opt/homebrew/etc/rustup/settings.toml"))?
        && !denies_path(crate::fetch_env::ca_bundle())?;
    for openssl in ["openssl", "openssl@3", "openssl@4", "openssl@5"] {
        homebrew_var &= denies_path(
            &Path::new("/opt/homebrew/etc")
                .join(openssl)
                .join("openssl.cnf"),
        )?;
    }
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

#[cfg(test)]
mod tests {
    #[test]
    fn probe_reads_the_configured_registry_for_online_checks_only() {
        let cfg: hgl_ai_config::Config =
            toml::from_str("host='fixture'\n[egress]\nregistry_probe_host='registry.example.test'")
                .unwrap();
        let probe = super::FetchProbe {
            config: Some(&cfg),
            ..Default::default()
        };
        assert_eq!(probe.registry_target(true), "registry.example.test");
        assert_eq!(probe.registry_target(false), "-");
        let mut egress = cfg.egress;
        egress.registry_probe_host = "registry.example.test:8080".into();
        assert!(egress.validate().is_err());
    }
    use super::*;

    /// hgl-ai#617: a canary has its own limit, cut to what remains of the probe's one
    /// deadline; past it, none runs. Scripted instants.
    #[test]
    fn a_canary_gets_what_remains_of_the_deadline() {
        let start = Instant::now();
        let deadline = start + FETCH_DEADLINE;
        assert_eq!(
            check_limit(deadline, start, REGISTRY_LIMIT),
            Some(REGISTRY_LIMIT)
        );
        let late = deadline - Duration::from_secs(21);
        assert_eq!(
            check_limit(deadline, late, REGISTRY_LIMIT),
            Some(Duration::from_secs(21))
        );
        assert_eq!(check_limit(deadline, deadline, CHECK_LIMIT), None);
        assert_eq!(
            check_limit(deadline, deadline + Duration::from_secs(1), CHECK_LIMIT),
            None
        );
        // The observer and both registry requests, each at its whole limit, fit.
        assert!(3 * REGISTRY_LIMIT <= FETCH_DEADLINE);
    }

    #[test]
    fn a_failed_canary_is_named() {
        assert_eq!(
            failed("cargo-registry", Outcome::TimedOut).to_string(),
            format!("{FAILED} cargo-registry timed out")
        );
        assert_eq!(
            failed("node-ca-bundle", Outcome::Failed).to_string(),
            format!("{FAILED} node-ca-bundle")
        );
    }
}
