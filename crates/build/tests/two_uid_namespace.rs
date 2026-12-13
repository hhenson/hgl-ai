//! Builds and runs the two-UID worktree acceptance (`worktree.rs`,
//! `separate_builder_user_fetches_seat_snapshot_read_only`) in a disposable rootless
//! container, and proves the fixture removes its storage on every exit path
//! (hgl-ai#1361). The scripted cases use a fake `podman`. The live case needs Linux,
//! rootless Podman, the network, `HGL_AI_TASK_DIR` and a committed checkout:
//!
//! `cargo test -p hgl-ai-build --locked --features integration-tests
//! --test two_uid_namespace -- --ignored --nocapture`

#![cfg(feature = "integration-tests")]

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

const IMAGE: &str = "hgl-two-uid-fixture";
const CONTAINERFILE: &str = "FROM docker.io/library/ubuntu:26.04@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db\n\
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends build-essential ca-certificates git && rm -rf /var/lib/apt/lists/*\n";
/// Run under `podman unshare`, where the storage's subordinate UIDs are this user's.
const REMOVE: &str = r#"
trap '' TERM INT
podman --cgroup-manager=cgroupfs --root "$1/storage" --runroot "$1/run" system reset --force
umount -R "$1/storage" 2>/dev/null
chmod -R u+rwX "$1"
rm -rf "$1"
"#;

/// The first SIGTERM or SIGINT received; 0 until then.
static RECEIVED: AtomicI32 = AtomicI32::new(0);

extern "C" fn record(signum: libc::c_int) {
    let _ = RECEIVED.compare_exchange(0, signum, Ordering::SeqCst, Ordering::SeqCst);
}

fn disposition(signum: libc::c_int, handler: libc::sighandler_t) {
    // SAFETY: `record` only stores to an atomic; the other values are the libc constants.
    assert_ne!(unsafe { libc::signal(signum, handler) }, libc::SIG_ERR);
}

/// The fixture's scratch directory and the environment its Podman runs in. Dropping it
/// removes the directory.
struct Scratch {
    dir: PathBuf,
    env: Vec<(&'static str, OsString)>,
    removed: bool,
}

impl Scratch {
    fn new(dir: PathBuf, path: OsString) -> Self {
        let env = vec![
            ("PATH", path),
            ("HOME", dir.join("home").into()),
            ("TMPDIR", dir.join("tmp").into()),
            ("XDG_RUNTIME_DIR", dir.join("xdg").into()),
            ("CONTAINERS_STORAGE_CONF", dir.join("storage.toml").into()),
        ];
        Self {
            dir,
            env,
            removed: false,
        }
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .envs(self.env.iter().map(|(k, v)| (k, v)));
        command
    }

    fn storage_conf(&self) -> Result<(), String> {
        let conf = self.dir.join("storage.toml");
        let dir = self.dir.display();
        std::fs::write(
            &conf,
            format!("[storage]\ndriver = \"overlay\"\ngraphroot = \"{dir}/storage\"\nrunroot = \"{dir}/run\"\n"),
        )
        .map_err(|e| format!("{}: {e}", conf.display()))
    }

    fn make(&self, names: &[&str]) -> Result<(), String> {
        for name in names {
            let dir = self.dir.join(name);
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        std::fs::set_permissions(self.dir.join("xdg"), std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("xdg mode: {e}"))
    }

    fn remove(&self) -> Result<(), String> {
        let failed = |why: String| format!("cleanup of {} failed: {why}", self.dir.display());
        if !self.dir.exists() {
            return Ok(());
        }
        if self.dir.join("storage").exists() {
            self.make(&["home", "tmp", "xdg", "run"]).map_err(failed)?;
            if !self.dir.join("storage.toml").exists() {
                self.storage_conf().map_err(failed)?;
            }
            // Its own process group: a signal for the fixture's group leaves it running.
            let output = self
                .command("podman")
                .args(["unshare", "sh", "-c", REMOVE, "sh"])
                .arg(&self.dir)
                .process_group(0)
                .output()
                .map_err(|e| failed(format!("podman unshare: {e}")))?;
            if !output.status.success() {
                let said = String::from_utf8_lossy(&output.stderr);
                return Err(failed(format!("{}: {}", output.status, said.trim())));
            }
        }
        match std::fs::remove_dir_all(&self.dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(failed(e.to_string())),
            _ => Ok(()),
        }
    }

    /// Remove the scratch. The failure of `ran` wins over a cleanup failure.
    fn finish(mut self, ran: Result<(), String>) -> Result<(), String> {
        self.removed = true;
        match (ran, self.remove()) {
            (Ok(()), removed) => {
                if removed.is_ok() {
                    println!("cleaned: {}", self.dir.display());
                }
                removed
            }
            (Err(ran), removed) => {
                if let Err(e) = removed {
                    eprintln!("{e}");
                }
                Err(ran)
            }
        }
    }

    /// Run one step, killing it when a signal arrives.
    fn step(&self, what: &str, command: &mut Command) -> Result<(), String> {
        let interrupted = || format!("{what}: interrupted");
        if RECEIVED.load(Ordering::SeqCst) != 0 {
            return Err(interrupted());
        }
        let mut child = command.spawn().map_err(|e| format!("{what}: {e}"))?;
        loop {
            if let Some(status) = child.try_wait().map_err(|e| format!("{what}: {e}"))? {
                return match status.success() {
                    true => Ok(()),
                    false => Err(format!("{what}: {status}")),
                };
            }
            if RECEIVED.load(Ordering::SeqCst) != 0 {
                let _ = child.kill();
                let _ = child.wait();
                return Err(interrupted());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn exercise(&self, src: &Path, sysroot: &Path) -> Result<(), String> {
        std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o777))
            .map_err(|e| format!("scratch mode: {e}"))?;
        self.make(&[
            "tmp", "task", "target", "cargo", "home", "xdg", "storage", "run",
        ])?;
        self.storage_conf()?;
        let containerfile = self.dir.join("Containerfile");
        std::fs::write(&containerfile, CONTAINERFILE).map_err(|e| format!("Containerfile: {e}"))?;
        let podman = || {
            let mut command = self.command("podman");
            command.arg("--cgroup-manager=cgroupfs");
            command
        };
        self.step(
            "podman build",
            podman()
                .args(["build", "--quiet", "--tag", IMAGE, "--file"])
                .arg(&containerfile)
                .arg(&self.dir),
        )?;
        let run = |network: &str, cargo: &[&str]| {
            let mut command = podman();
            command.args(["run", "--rm"]);
            for (host, mount) in [
                (src, "/src:ro"),
                (&self.dir, "/work:rw"),
                (sysroot, "/opt/toolchain:ro"),
            ] {
                let mut volume = OsString::from(host);
                volume.push(":");
                volume.push(mount);
                command.arg("--volume").arg(volume);
            }
            for variable in [
                "HOME=/work/home",
                "TMPDIR=/work/tmp",
                "CARGO_HOME=/work/cargo",
                "CARGO_TARGET_DIR=/work/target",
                "CARGO_TERM_COLOR=never",
                "HGL_AI_TASK_DIR=/work/task",
                "HGL_TEST_TWO_UID=1",
                "GIT_CONFIG_GLOBAL=/dev/null",
                "GIT_CONFIG_NOSYSTEM=1",
                "RUSTC=/opt/toolchain/bin/rustc",
                "RUSTDOC=/opt/toolchain/bin/rustdoc",
            ] {
                command.args(["--env", variable]);
            }
            command
                .arg(format!("--network={network}"))
                .args([IMAGE, "/opt/toolchain/bin/cargo"])
                .args(cargo);
            command
        };
        let manifest = ["--manifest-path", "/src/Cargo.toml", "--locked"];
        self.step(
            "cargo fetch",
            &mut run("host", &[&["fetch"][..], &manifest].concat()),
        )?;
        let test = [
            &["test"][..],
            &manifest,
            &["-p", "hgl-ai-build", "--offline"],
            &["--features", "integration-tests", "--test", "worktree"],
            &["separate_builder_user_fetches_seat_snapshot_read_only"],
            &["--", "--exact", "--nocapture"],
        ]
        .concat();
        self.step("two-UID test", &mut run("none", &test))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.removed
            && let Err(e) = self.remove()
        {
            eprintln!("{e}");
        }
    }
}

fn output(command: &mut Command) -> Result<String, String> {
    let output = command.output().map_err(|e| format!("{command:?}: {e}"))?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{command:?}: {}: {}", output.status, said.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn fixture(task: &Path, src: &Path) -> Result<(), String> {
    let git = |args: &[&str]| output(Command::new("git").arg("-C").arg(src).args(args));
    if !git(&["status", "--porcelain"])?.is_empty() {
        return Err("commit the complete fixture first; the checkout must be clean".into());
    }
    println!("checkout: {}", git(&["rev-parse", "HEAD"])?);
    let sysroot = PathBuf::from(output(Command::new("rustc").args(["--print", "sysroot"]))?);
    let tmp = task.join("tmp");
    std::fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let dir = tempfile::Builder::new()
        .prefix("two-uid-")
        .tempdir_in(&tmp)
        .map_err(|e| format!("scratch: {e}"))?
        .keep();
    println!("scratch: {}", dir.display());
    let scratch = Scratch::new(dir, std::env::var_os("PATH").unwrap_or_default());
    let ran = scratch.exercise(src, &sysroot);
    scratch.finish(ran)
}

/// The fixture as a process: a SIGTERM or SIGINT is delivered once the scratch is gone.
fn launch(task: &Path, src: &Path) -> Result<(), String> {
    for signum in [libc::SIGTERM, libc::SIGINT] {
        let handler: extern "C" fn(libc::c_int) = record;
        disposition(signum, handler as libc::sighandler_t);
    }
    let ran = fixture(task, src);
    let signum = RECEIVED.load(Ordering::SeqCst);
    if signum != 0 {
        if let Err(e) = &ran {
            eprintln!("{e}");
        }
        disposition(signum, libc::SIG_DFL);
        // SAFETY: raise has no memory-safety preconditions.
        unsafe { libc::raise(signum) };
    }
    ran
}

#[test]
#[ignore = "needs rootless Podman, the network and a committed checkout; see the file's notes"]
fn two_uid_acceptance_in_a_rootless_container() {
    let task = std::env::var_os("HGL_AI_TASK_DIR").expect("set HGL_AI_TASK_DIR");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let task = Path::new(&task).canonicalize().unwrap();
    launch(&task, &src.canonicalize().unwrap()).unwrap();
}

// The scripted cases.

const CHILD: &str = "HGL_TEST_TWO_UID_FIXTURE";
const WATCHDOG: Duration = Duration::from_secs(120);

/// A `podman` that logs its calls beside itself and is steered by files there.
/// `unshare` runs its command, so the removal script runs as written.
const PODMAN: &str = r#"#!/bin/sh
state=${0%/*}
case $1 in
  unshare)
    echo unshare >>"$state/calls"
    if [ -e "$state/fail-unshare" ]; then echo 'Device or resource busy' >&2; exit 1; fi
    if [ -e "$state/hold-unshare" ]; then
      : >"$state/holding"
      while [ -e "$state/hold-unshare" ]; do sleep 0.05; done
    fi
    shift
    exec "$@" ;;
esac
echo "$*" >>"$state/calls"
case " $* " in
  *' build '*)
    if [ -e "$state/fail-build" ]; then exit 7; fi
    # What the removal has to cope with: a read-only directory in the storage.
    layer=${HOME%/home}/storage/overlay/layer
    mkdir -p "$layer" && : >"$layer/file" && chmod 555 "$layer"
    if [ -e "$state/hang-build" ]; then : >"$state/building"; exec sleep 600; fi ;;
esac
"#;

struct Fakes {
    temp: tempfile::TempDir,
}

/// Remove `path` through directory handles with no-follow semantics (`remove_at`), so
/// read-only layers like `storage/overlay/layer` (`chmod 555`) are made writable via
/// `fchmod` on open handles and removed without following any swapped symlink (hgl-ai#1991).
fn remove_confined(path: &Path) {
    use std::os::unix::ffi::OsStrExt as _;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    let Ok(dir) = std::fs::File::open(parent) else {
        return;
    };
    let Ok(name) = std::ffi::CString::new(name.as_bytes()) else {
        return;
    };
    let _ = hgl_ai_seatbelt::remove_at(&dir, &name);
}

impl Drop for Fakes {
    fn drop(&mut self) {
        remove_confined(self.temp.path());
    }
}

impl Fakes {
    fn new() -> Self {
        let this = Self {
            temp: tempfile::tempdir().unwrap(),
        };
        for (name, script) in [
            ("podman", PODMAN),
            ("rustc", "#!/bin/sh\necho /toolchain\n"),
        ] {
            let file = this.state().join(name);
            std::fs::write(&file, script).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        this
    }

    fn state(&self) -> &Path {
        self.temp.path()
    }

    fn flag(&self, name: &str) {
        std::fs::write(self.state().join(name), "").unwrap();
    }

    fn path(&self) -> OsString {
        let mut path = OsString::from(self.state());
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        path
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.state().join("calls")).unwrap_or_default()
    }

    fn scratch(&self) -> (Scratch, PathBuf) {
        let dir = self.state().join("two-uid-test");
        std::fs::create_dir(&dir).unwrap();
        (Scratch::new(dir.clone(), self.path()), dir)
    }

    fn run(&self) -> (Result<(), String>, PathBuf) {
        let (scratch, dir) = self.scratch();
        let ran = scratch.exercise(Path::new("/checkout"), Path::new("/toolchain"));
        (scratch.finish(ran), dir)
    }
}

#[test]
fn a_run_removes_its_scratch_through_its_own_storage() {
    let fakes = Fakes::new();
    let (ran, dir) = fakes.run();
    ran.unwrap();
    assert!(!dir.exists());
    let calls = fakes.calls();
    let reset = format!(
        "--cgroup-manager=cgroupfs --root {0}/storage --runroot {0}/run system reset --force",
        dir.display()
    );
    assert!(calls.contains(&format!("unshare\n{reset}\n")), "{calls}");
    assert!(calls.contains("--network=host"), "{calls}");
    assert!(
        calls.contains("--network=none hgl-two-uid-fixture /opt/toolchain/bin/cargo test"),
        "{calls}"
    );
}

#[test]
fn a_failed_step_is_reported_after_the_removal() {
    let fakes = Fakes::new();
    fakes.flag("fail-build");
    let (ran, dir) = fakes.run();
    let error = ran.unwrap_err();
    assert!(error.starts_with("podman build: "), "{error}");
    assert!(!dir.exists());
}

#[test]
fn a_failed_removal_does_not_hide_the_failed_step() {
    let fakes = Fakes::new();
    fakes.flag("fail-build");
    fakes.flag("fail-unshare");
    let (ran, dir) = fakes.run();
    let error = ran.unwrap_err();
    assert!(error.starts_with("podman build: "), "{error}");
    assert!(dir.exists());
}

#[test]
fn a_failed_removal_fails_a_successful_run() {
    let fakes = Fakes::new();
    fakes.flag("fail-unshare");
    let (ran, dir) = fakes.run();
    let error = ran.unwrap_err();
    assert!(error.contains("Device or resource busy"), "{error}");
    assert!(dir.exists());
}

#[test]
fn dropping_fakes_after_a_failed_removal_cleans_the_read_only_layer() {
    struct RestoreMode(PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = outside_dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept"), "yes").unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o555)).unwrap();
    let _restore_outside = RestoreMode(outside.clone());

    let root = {
        let fakes = Fakes::new();
        fakes.flag("fail-unshare");
        let (ran, dir) = fakes.run();
        assert!(ran.is_err());
        let layer = dir.join("storage/overlay/layer");
        assert!(layer.join("file").is_file());
        assert_eq!(
            std::fs::symlink_metadata(&layer)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        std::os::unix::fs::symlink(&outside, dir.join("storage/link")).unwrap();
        fakes.state().to_path_buf()
    };
    assert!(
        !root.exists(),
        "Fakes::drop must remove read-only layers before TempDir drops: {}",
        root.display()
    );
    assert_eq!(
        std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("kept")).unwrap(),
        "yes"
    );
}

#[test]
fn a_scratch_without_storage_needs_no_podman() {
    let fakes = Fakes::new();
    let (scratch, dir) = fakes.scratch();
    scratch.finish(Ok(())).unwrap();
    assert!(!dir.exists());
    assert_eq!(fakes.calls(), "");
}

#[test]
fn a_panic_removes_the_scratch() {
    let fakes = Fakes::new();
    let (scratch, dir) = fakes.scratch();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        scratch
            .exercise(Path::new("/checkout"), Path::new("/toolchain"))
            .unwrap();
        panic!("after the build");
    }));
    assert!(panicked.is_err());
    assert!(!dir.exists());
}

/// What [`Fixture`] runs; nothing in an ordinary run.
#[test]
fn child() {
    if let Some(task) = std::env::var_os(CHILD) {
        let task = PathBuf::from(task);
        launch(&task, &task.join("src")).unwrap();
    }
}

/// The whole fixture as its own process group, over a committed checkout and the fakes.
struct Fixture {
    child: Child,
    fakes: Fakes,
}

impl Fixture {
    fn start(flag: &str, marker: &str) -> Self {
        let fakes = Fakes::new();
        fakes.flag(flag);
        let src = fakes.state().join("task/src");
        std::fs::create_dir_all(&src).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&src)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "--quiet"]);
        git(&["commit", "--quiet", "--allow-empty", "-m", "head"]);
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child", "--nocapture"])
            .env(CHILD, fakes.state().join("task"))
            .env("PATH", fakes.path())
            .stdin(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut this = Self { child, fakes };
        let marker = this.fakes.state().join(marker);
        let end = Instant::now() + WATCHDOG;
        while !marker.exists() {
            assert_eq!(this.child.try_wait().unwrap(), None, "the fixture ended");
            assert!(Instant::now() < end, "waited too long for {marker:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
        this
    }

    /// Signal the fixture, or its whole group as a terminal does.
    fn signal(&self, signum: libc::c_int, group: bool) {
        let pid = libc::pid_t::try_from(self.child.id()).unwrap();
        // SAFETY: kill has no memory-safety preconditions; the child is not yet reaped.
        let sent = unsafe { libc::kill(if group { -pid } else { pid }, signum) };
        assert_eq!(sent, 0);
    }

    /// The signal that ended it, once its scratch is checked to be gone.
    fn ended_by(mut self) -> Option<i32> {
        let end = Instant::now() + WATCHDOG;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < end, "the fixture did not end");
            std::thread::sleep(Duration::from_millis(20));
        };
        let left: Vec<_> = std::fs::read_dir(self.fakes.state().join("task/tmp"))
            .unwrap()
            .collect();
        assert!(left.is_empty(), "{left:?}");
        assert!(self.fakes.calls().contains("system reset --force"));
        status.signal()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(self.fakes.state().join("hold-unshare"));
    }
}

#[test]
fn a_signal_during_a_step_removes_the_scratch_and_then_ends_the_fixture() {
    for (signum, group) in [(libc::SIGTERM, false), (libc::SIGINT, true)] {
        let fixture = Fixture::start("hang-build", "building");
        fixture.signal(signum, group);
        assert_eq!(fixture.ended_by(), Some(signum));
    }
}

#[test]
fn a_signal_during_the_removal_is_delivered_after_it() {
    for (signum, group) in [(libc::SIGTERM, false), (libc::SIGINT, true)] {
        let fixture = Fixture::start("hold-unshare", "holding");
        fixture.signal(signum, group);
        std::fs::remove_file(fixture.fakes.state().join("hold-unshare")).unwrap();
        assert_eq!(fixture.ended_by(), Some(signum));
    }
}
