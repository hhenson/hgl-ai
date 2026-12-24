//! The Rust toolchain a checkout pins (hgl-ai#703). Steps of a profiled macOS builder
//! cannot write the rustup home, so a pin that is not installed makes rustup fail in
//! the first step (`could not create temp file ... Operation not permitted`). The
//! builder installs the pin before the first step, with the dependency fetch and
//! outside every profile, as its own user.
//!
//! The pin comes from the checkout, which is untrusted. The builder reads
//! `rust-toolchain(.toml)` itself and names to rustup only a channel, components and
//! targets of a bounded form; a name that is not of that form stops the build, named.
//! It never runs rustup in the checkout, and never installs from a `path` or a
//! `profile` the file names: the install is `--profile minimal` plus `rustfmt`,
//! `clippy` and what the file lists, as the builder images install their pins.
//!
//! Without rustup nothing can install a pin (hgl-ai#4539): the Rust on the builder's
//! `PATH` is what every step gets, so a build whose checkout names another ends there.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cap::CapSpec;

use super::Cancel;
use super::launch::Launcher;

/// The largest toolchain file read.
const PIN_BYTES: u64 = 64 << 10;
/// The most components, and the most targets, a file may name.
const MAX_NAMES: usize = 16;
/// What every build of a checkout needs besides what its file lists: the recipes' fmt
/// and clippy steps.
const BASE_COMPONENTS: [&str; 2] = ["clippy", "rustfmt"];
/// How long another build's install is waited for, and how long one install may run.
const LOCK_WAIT: Duration = Duration::from_secs(30 * 60);
const INSTALL_TIME: Duration = Duration::from_secs(30 * 60);
const QUERY_TIME: Duration = Duration::from_secs(2 * 60);

/// The toolchain a checkout pins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pin {
    pub channel: String,
    /// Sorted, with [`BASE_COMPONENTS`].
    pub components: Vec<String>,
    pub targets: Vec<String>,
}

/// Whose pin holds for `src`: the nearest directory with one, up to `checkout`, as rustup
/// has it. A unit has none of its own.
pub(crate) fn pin_dir<'a>(src: &'a Path, checkout: &'a Path) -> &'a Path {
    let has = |dir: &Path| {
        ["rust-toolchain", "rust-toolchain.toml"]
            .iter()
            .any(|name| dir.join(name).symlink_metadata().is_ok())
    };
    src.ancestors()
        .take_while(|dir| dir.starts_with(checkout))
        .find(|dir| has(dir))
        .unwrap_or(checkout)
}

/// The pin of the checkout at `src`, if it has one: `rust-toolchain` before
/// `rust-toolchain.toml`, as rustup reads them.
pub(crate) fn read_pin(src: &Path) -> Result<Option<Pin>, String> {
    for name in ["rust-toolchain", "rust-toolchain.toml"] {
        // One open, no link followed and no wait for a writer: the descriptor is what is
        // checked and read, so a checkout that changes meanwhile cannot block the
        // builder or make it read past the limit.
        let file = {
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(src.join(name))
        };
        let file = match file {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                return Err(format!("{name} is not a regular file"));
            }
            Err(e) => return Err(format!("{name}: {e}")),
        };
        if !file
            .metadata()
            .map_err(|e| format!("{name}: {e}"))?
            .is_file()
        {
            return Err(format!("{name} is not a regular file"));
        }
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(&file, PIN_BYTES + 1), &mut bytes)
            .map_err(|e| format!("{name}: {e}"))?;
        if bytes.len() as u64 > PIN_BYTES {
            return Err(format!("{name} is larger than {PIN_BYTES} bytes"));
        }
        let text = String::from_utf8(bytes).map_err(|_| format!("{name} is not UTF-8"))?;
        return parse_pin(name, &text);
    }
    Ok(None)
}

fn parse_pin(name: &str, text: &str) -> Result<Option<Pin>, String> {
    // rustup's rule: a `rust-toolchain` of one line is the channel alone; anything else
    // (comments, several lines) is TOML.
    let (channel, components, targets) = if name == "rust-toolchain" && text.lines().count() == 1 {
        (text.trim().to_owned(), Vec::new(), Vec::new())
    } else {
        let doc: toml::Table = toml::from_str(text).map_err(|_| format!("{name} is not TOML"))?;
        let Some(table) = doc.get("toolchain").and_then(|t| t.as_table()) else {
            return Ok(None);
        };
        if table.contains_key("path") {
            return Err(format!("{name} names a toolchain path"));
        }
        let Some(channel) = table.get("channel") else {
            return Ok(None);
        };
        let channel = channel
            .as_str()
            .ok_or_else(|| format!("{name}: channel is not a string"))?
            .to_owned();
        (
            channel,
            names(name, table, "components")?,
            names(name, table, "targets")?,
        )
    };
    if !channel_ok(&channel) {
        return Err(format!(
            "{name}: channel is not stable, beta, nightly[-YYYY-MM-DD] or a release (N.N[.N])"
        ));
    }
    let mut components = components;
    components.extend(BASE_COMPONENTS.map(String::from));
    components.sort();
    components.dedup();
    let mut targets = targets;
    targets.sort();
    targets.dedup();
    Ok(Some(Pin {
        channel,
        components,
        targets,
    }))
}

fn names(file: &str, table: &toml::Table, key: &str) -> Result<Vec<String>, String> {
    let Some(value) = table.get(key) else {
        return Ok(Vec::new());
    };
    let list = value
        .as_array()
        .filter(|a| a.len() <= MAX_NAMES)
        .ok_or_else(|| format!("{file}: {key} is not a list of at most {MAX_NAMES}"))?;
    list.iter()
        .map(|v| match v.as_str() {
            Some(s) if name_ok(s) && key == "components" => Ok(canonical(s).to_owned()),
            Some(s) if name_ok(s) => Ok(s.to_owned()),
            _ => Err(format!("{file}: {key} has a name of an unsupported form")),
        })
        .collect()
}

/// rustup's name for a component: it accepts `rustfmt-preview`, `clippy-preview` and
/// `miri-preview`, and lists them as `rustfmt`, `clippy` and `miri`.
fn canonical(component: &str) -> &str {
    match component {
        "rustfmt-preview" => "rustfmt",
        "clippy-preview" => "clippy",
        "miri-preview" => "miri",
        other => other,
    }
}

/// `stable`, `beta`, `nightly`, `beta-` or `nightly-` and a date, or a release.
fn channel_ok(c: &str) -> bool {
    let digits = |s: &str, n: std::ops::RangeInclusive<usize>| {
        n.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
    };
    match c.split_once('-') {
        None => {
            matches!(c, "stable" | "beta" | "nightly") || {
                let parts: Vec<&str> = c.split('.').collect();
                (2..=3).contains(&parts.len()) && parts.iter().all(|p| digits(p, 1..=4))
            }
        }
        Some((kind, date)) => {
            let d: Vec<&str> = date.split('-').collect();
            matches!(kind, "beta" | "nightly")
                && d.len() == 3
                && digits(d[0], 4..=4)
                && digits(d[1], 2..=2)
                && digits(d[2], 2..=2)
        }
    }
}

/// A component or target name: lower-case, digits, `-`, `_` and `.`, not starting with
/// a punctuation mark.
fn name_ok(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
}

/// What one rustup invocation did.
pub(crate) struct Ran {
    pub ok: bool,
    /// Its output, bounded.
    pub text: String,
}

/// One rustup invocation: a label for its log, and its arguments.
pub(crate) type Rustup<'a> = dyn FnMut(&str, &[String]) -> Result<Ran, String> + 'a;

/// What [`provision`] found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Provisioned {
    /// Everything the pin needs was installed already: rustup ran only to look.
    Warm,
    Installed,
}

/// The labels of rustup's invocations, so the names of their logs (`rustup-LABEL.log`).
const LABELS: [&str; 4] = ["list", "components", "targets", "install"];

/// The log of [`check_rustc`]'s `rustc`.
const RUSTC_LOG: &str = "rustc-version.log";

/// Whether `name` is the name of one of an install's logs in a build's log directory, or
/// of the version check's (`build log` reads them: the error of a failed one names it).
pub(crate) fn is_log(name: &str) -> bool {
    name == RUSTC_LOG
        || name
            .strip_prefix("rustup-")
            .and_then(|s| s.strip_suffix(".log"))
            .is_some_and(|label| LABELS.contains(&label))
}

/// Why the pin could not be provisioned, and the invocation whose log says more.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Failure {
    pub msg: String,
    pub label: Option<&'static str>,
}

impl From<String> for Failure {
    fn from(msg: String) -> Failure {
        Failure { msg, label: None }
    }
}

/// Install the pin unless it is installed. `rustup` runs one invocation: a label for
/// its log, and its arguments.
pub(crate) fn provision(pin: &Pin, rustup: &mut Rustup) -> Result<Provisioned, Failure> {
    if present(pin, rustup)?.is_none() {
        return Ok(Provisioned::Warm);
    }
    let mut args: Vec<String> = ["toolchain", "install", &pin.channel]
        .into_iter()
        .chain(["--profile", "minimal", "--no-self-update"])
        .map(String::from)
        .collect();
    for (flag, list) in [("-c", &pin.components), ("-t", &pin.targets)] {
        for name in list {
            args.extend([flag.to_owned(), name.clone()]);
        }
    }
    if !rustup("install", &args)?.ok {
        return Err(Failure {
            msg: format!(
                "rustup could not install the pinned toolchain {}",
                pin.channel
            ),
            label: Some("install"),
        });
    }
    if let Some(label) = present(pin, rustup)? {
        return Err(Failure {
            msg: format!(
                "the pinned toolchain {} is incomplete after its install",
                pin.channel
            ),
            label: Some(label),
        });
    }
    Ok(Provisioned::Installed)
}

/// The first check the installed toolchain fails, as its invocation's label, or `None`
/// when the toolchain and every component and target the pin needs are installed.
/// The listing of an uninstalled toolchain's components is never asked: rustup would
/// sync it.
fn present(pin: &Pin, rustup: &mut Rustup) -> Result<Option<&'static str>, String> {
    let args = |words: &[&str]| -> Vec<String> {
        words
            .iter()
            .map(|w| w.to_string())
            .chain(["--toolchain".into(), pin.channel.clone()])
            .collect()
    };
    let list = rustup("list", &["toolchain".to_owned(), "list".to_owned()])?;
    if !list.ok || !toolchain_listed(&list.text, &pin.channel) {
        return Ok(Some("list"));
    }
    let components = rustup("components", &args(&["component", "list", "--installed"]))?;
    if !components.ok
        || !pin
            .components
            .iter()
            .all(|c| component_listed(&components.text, c))
    {
        return Ok(Some("components"));
    }
    if pin.targets.is_empty() {
        return Ok(None);
    }
    let targets = rustup("targets", &args(&["target", "list", "--installed"]))?;
    let all = targets.ok
        && pin
            .targets
            .iter()
            .all(|t| targets.text.lines().any(|l| l.trim() == t));
    Ok((!all).then_some("targets"))
}

/// Whether `rustup toolchain list` names `channel`, alone or with a host triple (which
/// starts with a letter: a date does not).
fn toolchain_listed(list: &str, channel: &str) -> bool {
    list.lines()
        .filter_map(|l| l.split_whitespace().next())
        .any(|name| {
            name == channel
                || name
                    .strip_prefix(channel)
                    .and_then(|r| r.strip_prefix('-'))
                    .is_some_and(|triple| triple.starts_with(|c: char| c.is_ascii_alphabetic()))
        })
}

/// Whether the installed components (`rustup component list --installed`) include
/// `name`, canonical, as listed alone (`rust-src`) or with the host triple, which is
/// the suffix of the listed `rustc`. Whole names only: `rust` is neither `rust-src`
/// nor `rust-std-<host>`.
fn component_listed(installed: &str, name: &str) -> bool {
    let host = installed
        .lines()
        .find_map(|l| l.trim().strip_prefix("rustc-"));
    installed.lines().map(str::trim).any(|l| {
        l == name
            || host.is_some_and(|h| {
                l.strip_prefix(name)
                    .and_then(|r| r.strip_prefix('-'))
                    .is_some_and(|r| r == h)
            })
    })
}

/// What [`ensure`] reads and writes.
pub(crate) struct Ensure<'a> {
    /// The directory whose pin holds ([`pin_dir`]).
    pub src: &'a Path,
    /// The builder's `cargo`.
    pub cargo: Option<&'a Path>,
    /// The builder user's home, and its rustup home.
    pub home: &'a Path,
    pub rustup_home: Option<&'a Path>,
    /// The builder's `PATH`, where its `rustup` is found.
    pub path: &'a std::ffi::OsStr,
    /// The fetch cache's root: rustup's working directory.
    pub root: &'a Path,
    /// The install lock: inside a lane's own rustup home (BUILD-19), else in `root`.
    pub lock: &'a Path,
    pub log_dir: &'a Path,
    /// Starts each rustup invocation, recorded (BUILD-19).
    pub launcher: &'a Launcher,
}

/// The builder's install of the checkout's pin, before the first step: nothing when
/// the checkout pins none. One install at a time on a builder, under a lock in `root`
/// (the supervisor's), and each rustup invocation a capped child with its output in
/// `log_dir`. Where `cargo` is not a rustup proxy, [`check_rustc`] instead.
pub(crate) fn ensure(e: &Ensure<'_>, cancel: &Cancel) -> Result<(), String> {
    let Ensure {
        src,
        cargo,
        home,
        rustup_home,
        path,
        root,
        lock: lock_path,
        log_dir,
        launcher,
    } = *e;
    let Some(cargo) = cargo else {
        return Ok(());
    };
    let Some(pin) = read_pin(src)? else {
        return Ok(());
    };
    let Some(rustup) = crate::cache::fetch_env::rustup_proxy(cargo, path) else {
        return check_rustc(e, &pin.channel, cancel);
    };
    let rustup_home = rustup_home.ok_or_else(|| {
        "cargo is a rustup proxy with no usable rustup home for the builder account. \
         Set RUSTUP_HOME to the builder account's rustup directory (the default is .rustup \
         under the account's home)"
            .to_owned()
    })?;
    let _lock = lock(lock_path, cancel)?;
    let rustup = RustupRun {
        rustup: &rustup,
        home,
        rustup_home,
        host: None,
        cwd: root,
        log_dir,
        launcher,
    };
    let mut run = |label: &str, args: &[String]| rustup.run(label, args, cancel);
    let how = provision(&pin, &mut run).map_err(|f| match f.label {
        Some(label) => format!("{} (log: rustup-{label}.log)", f.msg),
        None => f.msg,
    })?;
    tracing::info!(channel = %pin.channel, ?how, "the pinned Rust toolchain");
    Ok(())
}

/// The directories of the Rust distribution that `program` belongs to: its `bin`, links
/// resolved, and `lib` and `libexec` beside it. Not the directory above them, which can hold
/// other files: an installer can have had `$HOME/.local` or `$HOME/.cargo` as its prefix.
/// Only of one that holds Rust's own `lib/rustlib`, and never of `home` or a directory
/// above it: a `cargo` in `$HOME/bin` has none.
pub(crate) fn distribution(program: &Path, home: &Path) -> Vec<PathBuf> {
    let root = || {
        let program = program.canonicalize().ok()?;
        let root = program
            .parent()
            .filter(|dir| dir.ends_with("bin"))?
            .parent()?;
        let home = home.canonicalize().ok()?;
        (!home.starts_with(root) && root.join("lib/rustlib").is_dir()).then(|| root.to_owned())
    };
    let dirs = root().map(|root| ["bin", "lib", "libexec"].map(|dir| root.join(dir)));
    let mut dirs: Vec<_> = dirs.into_iter().flatten().collect();
    dirs.retain(|dir| dir.is_dir());
    dirs
}

/// Without rustup: the `rustc` on the builder's `PATH` must be the `channel` that the
/// checkout names, as `ci/v3-gate.sh` has it.
fn check_rustc(e: &Ensure<'_>, channel: &str, cancel: &Cancel) -> Result<(), String> {
    let release = rustc_release(e, cancel).map_err(|why| {
        if cancel.is_cancelled() {
            return why;
        }
        format!(
            "the checkout names Rust {channel}, and {why}. {}",
            repair(channel)
        )
    })?;
    if !channel_allows(channel, &release) {
        return Err(format!(
            "the checkout names Rust {channel}, and the rustc on the builder's PATH is \
             {release}. {}",
            repair(channel)
        ));
    }
    tracing::info!(
        channel,
        release,
        "the Rust on PATH is what the checkout names"
    );
    Ok(())
}

/// What the operator does about a Rust that is not `channel`.
fn repair(channel: &str) -> String {
    format!(
        "The builder has no rustup to install it: the operator puts the Rust {channel} \
         distribution in place of the one on its PATH ($HOME/toolchain in a Mac build home), \
         or installs rustup"
    )
}

/// The `release:` of `rustc -vV`, run from the fetch cache's root and not in the checkout.
fn rustc_release(e: &Ensure<'_>, cancel: &Cancel) -> Result<String, String> {
    let rustc = crate::cache::fetch_env::find_on_path(e.path, "rustc")
        .ok_or("there is no rustc on the builder's PATH")?;
    let vars = [("HOME", e.home.as_os_str().to_owned())];
    let mut cmd = crate::cache::fetch_env::command(&rustc, e.root, &vars);
    cmd.arg("-vV");
    let readable: Vec<PathBuf> = super::program_dirs(&rustc)
        .chain(distribution(&rustc, e.home))
        .collect();
    let readable: Vec<&Path> = readable.iter().map(PathBuf::as_path).collect();
    let log = e.log_dir.join(RUSTC_LOG);
    let failed = |why: &str| format!("the rustc on the builder's PATH {why} (log: {RUSTC_LOG})");
    let r = e
        .launcher
        .start("toolchain", &[e.root], &readable)
        .map_err(|e| failed(&format!("could not be recorded: {e}")))?
        .run_piped(
            &cmd,
            CapSpec::new(8 << 30).with_time(QUERY_TIME),
            &log,
            cancel,
        );
    if r.stopped || cancel.is_cancelled() {
        return Err("stopped".into());
    }
    if let Some(why) = r.error {
        return Err(failed(&format!("did not start: {why}")));
    }
    if r.exit != Some(0) || r.limit.is_some() {
        return Err(failed("does not run"));
    }
    parse_release(&read_log(&log)).ok_or_else(|| failed("names no release"))
}

/// The release in the output of `rustc -vV`: a bounded run of version characters.
fn parse_release(out: &str) -> Option<String> {
    let release = out
        .lines()
        .find_map(|l| l.strip_prefix("release: "))?
        .trim();
    let ok = (1..=64).contains(&release.len())
        && release
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b));
    ok.then(|| release.to_owned())
}

/// Whether `release` is a Rust of `channel`: `1.100` allows each `1.100.N`, and `stable`,
/// `beta` and `nightly` each release of their kind. No release says a dated channel's
/// date, so none is allowed for one.
fn channel_allows(channel: &str, release: &str) -> bool {
    let (version, kind) = match release.split_once('-') {
        Some((version, kind)) => (version, kind.split('.').next().unwrap_or_default()),
        None => (release, "stable"),
    };
    match channel {
        "stable" | "beta" | "nightly" => kind == channel,
        _ => {
            kind == "stable"
                && version
                    .strip_prefix(channel)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        }
    }
}

/// How the builder runs rustup on one rustup home: each invocation a recorded, capped
/// child, its output in `log_dir`.
struct RustupRun<'a> {
    rustup: &'a Path,
    home: &'a Path,
    rustup_home: &'a Path,
    /// The host's own rustup home, where an install is copied from it.
    host: Option<&'a Path>,
    cwd: &'a Path,
    log_dir: &'a Path,
    launcher: &'a Launcher,
}

impl RustupRun<'_> {
    fn run(&self, label: &str, args: &[String], cancel: &Cancel) -> Result<Ran, String> {
        self.run_program(self.rustup, label, args, cancel)
    }

    /// `program` with `args`, as a rustup invocation: in the rustup home's environment,
    /// recorded, capped, logged as `rustup-LABEL.log`.
    fn run_program(
        &self,
        program: &Path,
        label: &str,
        args: &[String],
        cancel: &Cancel,
    ) -> Result<Ran, String> {
        let vars = [
            ("HOME", self.home.as_os_str().to_owned()),
            ("RUSTUP_HOME", self.rustup_home.as_os_str().to_owned()),
            ("RUSTUP_AUTO_INSTALL", "0".into()),
        ];
        let mut cmd = crate::cache::fetch_env::command(program, self.cwd, &vars);
        cmd.args(args);
        let time = if matches!(label, "install" | "default" | "seed" | "seed-copy") {
            INSTALL_TIME
        } else {
            QUERY_TIME
        };
        let log = self.log_dir.join(format!("rustup-{label}.log"));
        // What the installer writes: the rustup home (its lock is inside a lane's own).
        // The profile grants no home, so name where the program is: rustup is a link or
        // a file in the account's `.cargo/bin`. A copy also reads the host's toolchains.
        let mut readable: Vec<PathBuf> = super::program_dirs(program)
            .chain(self.host.and_then(|p| p.canonicalize().ok()))
            .collect();
        readable.sort();
        readable.dedup();
        let readable: Vec<&Path> = readable.iter().map(PathBuf::as_path).collect();
        let launch = self
            .launcher
            .start("toolchain", &[self.rustup_home, self.cwd], &readable)
            .map_err(|e| format!("rustup {label}: recording it: {e}"))?;
        let r = launch.run_piped(&cmd, CapSpec::new(8 << 30).with_time(time), &log, cancel);
        if let Some(e) = r.error {
            return Err(format!("rustup {label}: {e}"));
        }
        if r.stopped || cancel.is_cancelled() {
            return Err("stopped".into());
        }
        let ok = r.exit == Some(0) && r.limit.is_none();
        let text = read_log(&log);
        if !ok && label == "install" {
            tracing::warn!(log = %log.display(), "a toolchain's install failed");
        }
        Ok(Ran { ok, text })
    }
}

/// The install lock inside a lane's own rustup home (docs/build.md BUILD-19): a new
/// root has a new lock over a new installation.
pub(crate) const INSTALL_LOCK: &str = ".hgl-ai-install.lock";

/// Where a lane's provisioning logs go: inside the root, which goes with them.
const PROVISION_LOGS: &str = ".hgl-ai-provision";

/// [`default_toolchain`] with why there is none, for a refusal to name: the settings
/// file missing or unreadable, no default in it, or one of an unexpected form.
pub(crate) fn host_default(rustup_home: &Path) -> Result<String, String> {
    use std::io::Read as _;
    let file = rustup_home.join("settings.toml");
    let shown = file.display();
    let mut text = String::new();
    std::fs::File::open(&file)
        .and_then(|f| f.take(PIN_BYTES).read_to_string(&mut text))
        .map_err(|e| format!("names no default: {shown}: {e}"))?;
    let doc: toml::Table =
        toml::from_str(&text).map_err(|_| format!("names no default: {shown} is not TOML"))?;
    let name = doc
        .get("default_toolchain")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("names no default: {shown} has no default_toolchain"))?;
    if toolchain_name_ok(name) {
        Ok(name.to_owned())
    } else {
        Err(format!(
            "names no default of a usable form: {shown} names {:?}",
            crate::redact::single_line(name, 64)
        ))
    }
}

/// The toolchain a rustup home names as its default (`settings.toml`), read without
/// running rustup; `None` when it names none, or one of an unexpected form.
pub(crate) fn default_toolchain(rustup_home: &Path) -> Option<String> {
    use std::io::Read as _;
    let mut text = String::new();
    std::fs::File::open(rustup_home.join("settings.toml"))
        .ok()?
        .take(PIN_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    let doc: toml::Table = toml::from_str(&text).ok()?;
    let name = doc.get("default_toolchain")?.as_str()?;
    toolchain_name_ok(name).then(|| name.to_owned())
}

/// A toolchain name as rustup lists one: a channel, with or without a host triple.
pub(crate) fn toolchain_name_ok(name: &str) -> bool {
    name_ok(name)
        && (channel_ok(name)
            || ["stable-", "beta-", "nightly-"]
                .iter()
                .any(|p| name.starts_with(p))
            || name
                .split_once('-')
                .is_some_and(|(release, _)| channel_ok(release)))
}

/// Whether `channel` may be `[builder] rust_default`.
pub(crate) fn default_channel_ok(channel: &str) -> bool {
    channel_ok(channel)
}

/// What [`provision_default`] installs into.
pub(crate) struct Provision<'a> {
    /// The builder's `rustup`.
    pub rustup: &'a Path,
    pub home: &'a Path,
    /// The lane's own rustup home, `toolchain.<n>`.
    pub rustup_home: &'a Path,
    /// The toolchain to make its default.
    pub channel: &'a str,
    /// The host's own rustup home, read only: a toolchain of `channel` installed there
    /// is copied in place of an install.
    pub host: Option<&'a Path>,
    pub launcher: &'a Launcher,
}

/// The toolchain of `channel` installed in rustup home `host`, as a directory of its own
/// (a linked custom toolchain is not one): its name, `channel` alone or with the host
/// triple.
fn installed_in(host: &Path, channel: &str) -> Option<String> {
    let dir = host.join("toolchains");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| toolchain_name_ok(n) && toolchain_listed(n, channel))
        .collect();
    names.sort();
    names.into_iter().next()
}

/// Provision a lane's new rustup home before it takes a job (docs/build.md BUILD-19):
/// `channel`, with the base components `ensure` adds to a pin, installed and set as its
/// default, under the root's own install lock. A root that names a default already is
/// left as it is. The default it names now.
pub(crate) fn provision_default(p: &Provision<'_>, cancel: &Cancel) -> Result<String, String> {
    let logs = p.rustup_home.join(PROVISION_LOGS);
    std::fs::create_dir_all(&logs).map_err(|e| format!("{}: {e}", logs.display()))?;
    let _lock = lock(&p.rustup_home.join(INSTALL_LOCK), cancel)?;
    let rustup = RustupRun {
        rustup: p.rustup,
        home: p.home,
        rustup_home: p.rustup_home,
        host: p.host,
        cwd: p.rustup_home,
        log_dir: &logs,
        launcher: p.launcher,
    };
    let failed = |what: &str, label: &str| {
        format!(
            "rustup could not provision {} in {}: {what} (log: {}/rustup-{label}.log)",
            p.channel,
            p.rustup_home.display(),
            logs.display()
        )
    };
    // The base components `ensure` adds to a pin, checked on what is there and added
    // where missing; a toolchain rustup cannot read fails here (hgl-ai#778 r3 7180 F3).
    let complete = |channel: &str| -> Result<(), String> {
        let pin = Pin {
            channel: channel.to_owned(),
            components: BASE_COMPONENTS.map(String::from).to_vec(),
            targets: Vec::new(),
        };
        provision(&pin, &mut |label, args| rustup.run(label, args, cancel))
            .map(drop)
            .map_err(|f| failed(&f.msg, f.label.unwrap_or("install")))
    };
    if let Some(named) = default_toolchain(p.rustup_home) {
        complete(&named)?;
        return Ok(named);
    }
    // The host's own install, copied: a copy no former holder ever had (APFS clones it).
    let seeded = match p
        .host
        .and_then(|h| installed_in(h, p.channel).map(|n| (h, n)))
    {
        Some((host, name)) => {
            let source = host.join("toolchains").join(&name);
            let toolchains = p.rustup_home.join("toolchains");
            std::fs::create_dir_all(&toolchains)
                .map_err(|e| format!("{}: {e}", toolchains.display()))?;
            let target = toolchains.join(&name);
            let copy = |label: &str, clone: bool| -> Result<bool, String> {
                // What a failed attempt left goes first, whatever its modes: a copy into
                // an existing directory would nest the source inside it.
                remove_tree(&toolchains, &name)?;
                let mut args: Vec<String> = Vec::new();
                if clone && !cfg!(target_os = "macos") {
                    args.push("--reflink=auto".into());
                }
                args.extend([
                    "-R".to_owned(),
                    source.display().to_string(),
                    target.display().to_string(),
                ]);
                Ok(rustup
                    .run_program(Path::new("/bin/cp"), label, &args, cancel)?
                    .ok)
            };
            // On APFS one clonefile(2) clones the whole tree, whatever its size (a default
            // profile's docs are tens of thousands of files: a copy of each took 27 s on a
            // builder); elsewhere, cp.
            remove_tree(&toolchains, &name)?;
            let cloned = clone_tree(&source, &target).is_ok();
            if !(cloned || copy("seed", true)? || copy("seed-copy", false)?) {
                remove_tree(&toolchains, &name)?;
                return Err(failed(
                    "the host's toolchain could not be copied",
                    "seed-copy",
                ));
            }
            Some(name)
        }
        None => None,
    };
    // A seeded toolchain is completed; otherwise the channel is installed.
    let channel = seeded.unwrap_or_else(|| p.channel.to_owned());
    complete(&channel)?;
    let default = ["default".to_owned(), channel.clone()];
    if !rustup.run("default", &default, cancel)?.ok {
        return Err(failed("rustup default failed", "default"));
    }
    default_toolchain(p.rustup_home).ok_or_else(|| failed("no default is named", "default"))
}

/// `source`'s whole tree at `target` (which must not exist) in one `clonefile(2)`,
/// sharing its blocks: APFS only.
#[cfg(target_os = "macos")]
fn clone_tree(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    /// `CLONE_NOFOLLOW`: a link at `source` is cloned as a link, not followed.
    const CLONE_NOFOLLOW: u32 = 0x0001;
    let source = std::ffi::CString::new(source.as_os_str().as_bytes())?;
    let target = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: both are valid C strings for the call's duration.
    if unsafe { libc::clonefile(source.as_ptr(), target.as_ptr(), CLONE_NOFOLLOW) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn clone_tree(_source: &Path, _target: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// Remove `parent/name` and everything below it through directory handles, whatever
/// modes a copy left on it.
fn remove_tree(parent: &Path, name: &str) -> Result<(), String> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    let failed =
        |e: &dyn std::fmt::Display| format!("removing {}: {e}", parent.join(name).display());
    let dir = openat(
        CWD,
        parent,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| failed(&e))?;
    let name = std::ffi::CString::new(name).map_err(|e| failed(&e))?;
    match crate::cache::remove_at(&dir, &name) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(e) => Err(failed(&e)),
    }
}

fn read_log(log: &Path) -> String {
    use std::io::Read as _;
    let mut out = Vec::new();
    if let Ok(f) = std::fs::File::open(log) {
        let _ = f.take(1 << 20).read_to_end(&mut out);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The install lock, waited for at most [`LOCK_WAIT`] and not past a stop.
fn lock(path: &Path, cancel: &Cancel) -> Result<crate::lock::FileLock, String> {
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match crate::lock::FileLock::try_lock(path) {
            Ok(Some(l)) => return Ok(l),
            Ok(None) => {}
            Err(e) => return Err(format!("the toolchain lock: {e}")),
        }
        if cancel.is_cancelled() {
            return Err("stopped".into());
        }
        if Instant::now() >= deadline {
            return Err("another build's toolchain install did not finish in time".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(text: &str) -> Result<Option<Pin>, String> {
        parse_pin("rust-toolchain.toml", text)
    }

    #[test]
    fn a_pin_names_a_bounded_channel_components_and_targets() {
        let p = pin("[toolchain]\nchannel = \"1.100.0\"\ncomponents = [\"rust-src\", \"clippy\"]\ntargets = [\"wasm32-unknown-unknown\"]\nprofile = \"complete\"\n")
            .unwrap()
            .unwrap();
        assert_eq!(p.channel, "1.100.0");
        assert_eq!(p.components, ["clippy", "rust-src", "rustfmt"]);
        assert_eq!(p.targets, ["wasm32-unknown-unknown"]);
        for ok in [
            "stable",
            "beta",
            "nightly",
            "nightly-2026-11-02",
            "1.100",
            "1.98.1",
        ] {
            assert!(channel_ok(ok), "{ok}");
        }
        for bad in [
            "",
            "-stable",
            "stable;x",
            "1.100.0-aarch64-apple-darwin",
            "nightly-x",
            "1",
            "1.2.3.4",
            "../x",
            "1.100.0 ",
            "latest",
            "nightly-2026-1-02",
        ] {
            assert!(!channel_ok(bad), "{bad}");
        }
        assert!(pin("[toolchain]\nchannel = \"stable\"\ncomponents = [\"-c\"]\n").is_err());
        assert!(pin("[toolchain]\nchannel = \"stable\"\ntargets = [\"A\"]\n").is_err());
        assert!(pin("[toolchain]\npath = \"/x\"\nchannel = \"stable\"\n").is_err());
        assert!(pin("[toolchain]\nchannel = 1\n").is_err());
        assert!(pin("not toml [").is_err());
        let many = format!(
            "[toolchain]\nchannel = \"stable\"\ncomponents = [{}]\n",
            "\"x\",".repeat(17)
        );
        assert!(pin(&many).is_err());
        // No channel, or no toolchain table: rustup's own default applies.
        assert_eq!(pin("[toolchain]\ncomponents = [\"clippy\"]\n"), Ok(None));
        assert_eq!(pin("[other]\n"), Ok(None));
    }

    #[test]
    fn the_legacy_file_is_a_bare_channel_or_toml() {
        let legacy = |t: &str| parse_pin("rust-toolchain", t);
        assert_eq!(legacy("1.100.0\n").unwrap().unwrap().channel, "1.100.0");
        assert!(legacy("1.100.0\nstable\n").is_err());
        assert!(legacy("--help").is_err());
        let toml = legacy("[toolchain]\nchannel = \"beta\"\n")
            .unwrap()
            .unwrap();
        assert_eq!(toml.channel, "beta");
        // rustup's rule: more than one line is TOML, so a leading comment is one.
        let commented = legacy("# pinned\n[toolchain]\nchannel = \"1.100.0\"\n")
            .unwrap()
            .unwrap();
        assert_eq!(commented.channel, "1.100.0");
        assert!(legacy("# pinned\n1.100.0\n").is_err());
        // The `.toml` file is always TOML, one line or not.
        assert!(parse_pin("rust-toolchain.toml", "1.100.0\n").is_err());
    }

    #[test]
    fn a_component_is_its_whole_canonical_name() {
        let p = pin("[toolchain]\nchannel = \"stable\"\ncomponents = [\"rustfmt-preview\", \"clippy-preview\", \"miri-preview\"]\n")
            .unwrap()
            .unwrap();
        assert_eq!(p.components, ["clippy", "miri", "rustfmt"]);
        let installed = "cargo-aarch64-apple-darwin\nrustc-aarch64-apple-darwin\nrust-std-aarch64-apple-darwin\nrustfmt-aarch64-apple-darwin\nrust-src\n";
        assert!(component_listed(installed, "rustfmt"));
        assert!(component_listed(installed, "rust-src"));
        assert!(component_listed(installed, "rust-std"));
        assert!(!component_listed(installed, "rust"), "rust-std is not rust");
        assert!(!component_listed(installed, "rust-s"));
        assert!(!component_listed(installed, "clippy"));
        // The suffix must be the host's: another triple's component is another one.
        assert!(!component_listed(
            "rustc-aarch64-apple-darwin\nrustfmt-x86_64-unknown-linux-gnu\n",
            "rustfmt"
        ));
        // With no `rustc` listed the host is unknown, and only bare names match.
        assert!(!component_listed(
            "rustfmt-aarch64-apple-darwin\n",
            "rustfmt"
        ));
    }

    #[test]
    fn the_logs_are_five_fixed_names() {
        assert!(is_log("rustc-version.log"));
        for name in ["list", "components", "targets", "install"] {
            assert!(is_log(&format!("rustup-{name}.log")), "{name}");
        }
        for name in [
            "rustup-other.log",
            "rustup-rustc-version.log",
            "rustc-other.log",
            "rustup-install.log.bak",
            "rustup-.log",
            "rustup-*.log",
            "../rustup-install.log",
            "fetch-cargo.log",
        ] {
            assert!(!is_log(name), "{name}");
        }
    }

    /// hgl-ai#4539: the rule of `ci/v3-gate.sh`, and the channels it does not take.
    #[test]
    fn a_channel_allows_only_its_own_releases() {
        for (channel, release, allowed) in [
            ("1.100", "1.100.0", true),
            ("1.100", "1.100.3", true),
            ("1.100.1", "1.100.1", true),
            ("1.100.1", "1.100.0", false),
            ("1.100", "1.99.0", false),
            ("1.10", "1.100.0", false),
            ("1.100", "1.1000.0", false),
            ("1.100", "1.100.0-nightly", false),
            ("1.100", "1.100.0-beta.2", false),
            ("stable", "1.99.0", true),
            ("stable", "1.101.0-beta.1", false),
            ("beta", "1.101.0-beta.1", true),
            ("nightly", "1.102.0-nightly", true),
            ("nightly", "1.100.0", false),
            ("nightly-2026-12-01", "1.102.0-nightly", false),
        ] {
            assert_eq!(
                channel_allows(channel, release),
                allowed,
                "{channel} {release}"
            );
        }
    }

    #[test]
    fn a_release_is_one_bounded_version() {
        let out = "rustc 1.100.0 (abc 2026-12-01)\nbinary: rustc\nrelease: 1.100.0\n";
        assert_eq!(parse_release(out).as_deref(), Some("1.100.0"));
        for out in [
            "",
            "rustc 1.100.0\n",
            "release: \n",
            "release: 1.100 $(x)\n",
        ] {
            assert_eq!(parse_release(out), None, "{out}");
        }
    }

    /// hgl-ai#4539: what a fetch may read of a plain Rust is its own directories, and no
    /// other: not the home, nothing above it, and no directory of other files.
    #[test]
    fn a_distribution_is_what_rust_needs_beside_its_bin_and_never_the_home() {
        let d = tempfile::tempdir().unwrap();
        let top = d.path().canonicalize().unwrap();
        let home = top.join("home");
        let put = |root: &Path, dir: &str| {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            let cargo = root.join(dir).join("cargo");
            std::fs::write(&cargo, "").unwrap();
            cargo
        };
        for root in [&top, &home, &home.join("toolchain"), &home.join("other")] {
            std::fs::create_dir_all(root.join("lib/rustlib")).unwrap();
        }
        let toolchain = home.join("toolchain");
        let cargo = put(&toolchain, "bin");
        let whole = ["bin", "lib"].map(|dir| toolchain.join(dir));
        assert_eq!(distribution(&cargo, &home), whole);
        // By a link it is the same one, and not the directory of the link.
        std::fs::create_dir_all(home.join("links/bin")).unwrap();
        let link = home.join("links/bin/cargo");
        std::os::unix::fs::symlink(&cargo, &link).unwrap();
        assert_eq!(distribution(&link, &home), whole);
        std::fs::create_dir(toolchain.join("libexec")).unwrap();
        assert_eq!(distribution(&cargo, &home)[2], toolchain.join("libexec"));
        for (cargo, why) in [
            (put(&home, "bin"), "the home"),
            (put(&top, "bin"), "above the home"),
            (put(&home.join("other"), "tools"), "no bin"),
            (put(&home.join(".cargo"), "bin"), "no Rust in it"),
            (home.join("missing/bin/cargo"), "no program"),
        ] {
            assert_eq!(distribution(&cargo, &home), Vec::<PathBuf>::new(), "{why}");
        }
    }

    #[test]
    fn a_unit_has_the_pin_of_its_checkout_unless_it_has_its_own() {
        let outside = tempfile::tempdir().unwrap();
        let checkout = outside.path().join("src");
        let unit = checkout.join("units/demo");
        std::fs::create_dir_all(&unit).unwrap();
        for (dir, holds) in [
            (outside.path(), &checkout),
            (&checkout, &checkout),
            (&unit, &unit),
        ] {
            std::fs::write(dir.join("rust-toolchain.toml"), "").unwrap();
            assert_eq!(pin_dir(&unit, &checkout), holds);
        }
        assert_eq!(pin_dir(&checkout, &checkout), checkout);
    }

    #[test]
    fn read_pin_takes_a_regular_file_the_legacy_one_first() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(read_pin(d.path()), Ok(None));
        std::fs::write(
            d.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.99.0\"\n",
        )
        .unwrap();
        assert_eq!(read_pin(d.path()).unwrap().unwrap().channel, "1.99.0");
        std::fs::write(d.path().join("rust-toolchain"), "1.98.1\n").unwrap();
        assert_eq!(read_pin(d.path()).unwrap().unwrap().channel, "1.98.1");
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("real"), "1.98.1\n").unwrap();
        std::os::unix::fs::symlink(
            other.path().join("real"),
            other.path().join("rust-toolchain"),
        )
        .unwrap();
        assert!(
            read_pin(other.path())
                .unwrap_err()
                .contains("not a regular file")
        );
        let big = tempfile::tempdir().unwrap();
        std::fs::write(
            big.path().join("rust-toolchain.toml"),
            vec![b' '; PIN_BYTES as usize + 1],
        )
        .unwrap();
        assert!(read_pin(big.path()).is_err());
        // Exactly the limit is read.
        let edge = tempfile::tempdir().unwrap();
        let mut text = b"# ".to_vec();
        text.resize(PIN_BYTES as usize - 1, b'x');
        text.push(b'\n');
        std::fs::write(edge.path().join("rust-toolchain.toml"), &text).unwrap();
        assert_eq!(read_pin(edge.path()), Ok(None));
        // A pipe is not a regular file, and opening it does not wait for a writer.
        let fifo = tempfile::tempdir().unwrap();
        let name =
            std::ffi::CString::new(fifo.path().join("rust-toolchain").to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(
            read_pin(fifo.path())
                .unwrap_err()
                .contains("not a regular file")
        );
    }

    #[test]
    fn listings_match_a_toolchain_component_and_target() {
        let list = "stable-aarch64-apple-darwin (active, default)\n1.98.1-aarch64-apple-darwin\nnightly-2026-01-01-aarch64-apple-darwin\n";
        assert!(toolchain_listed(list, "stable"));
        assert!(toolchain_listed(list, "1.98.1"));
        assert!(toolchain_listed(list, "nightly-2026-01-01"));
        assert!(
            !toolchain_listed(list, "nightly"),
            "a dated nightly is not nightly"
        );
        assert!(!toolchain_listed(list, "1.98"));
        assert!(!toolchain_listed(list, "1.100.0"));
        let comps = "cargo-aarch64-apple-darwin\nrustc-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\nrust-src\nrustfmt-preview\n";
        assert!(component_listed(comps, "clippy"));
        assert!(component_listed(comps, "rust-src"));
        assert!(
            !component_listed(comps, "rustfmt"),
            "a preview is not rustfmt"
        );
        assert!(!component_listed(comps, "rust"));
    }

    /// A scripted rustup: what is installed, and every invocation it was asked.
    struct Fake {
        toolchains: String,
        components: String,
        targets: String,
        installs: bool,
        calls: Vec<Vec<String>>,
    }

    impl Fake {
        fn warm() -> Fake {
            Fake {
                toolchains: "1.100.0-aarch64-apple-darwin\n".into(),
                components: "rustc-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\nrustfmt-aarch64-apple-darwin\n".into(),
                targets: String::new(),
                installs: true,
                calls: Vec::new(),
            }
        }

        fn run(&mut self, label: &str, args: &[String]) -> Result<Ran, String> {
            self.calls.push(args.to_vec());
            let ok = |text: &str| {
                Ok(Ran {
                    ok: true,
                    text: text.into(),
                })
            };
            match label {
                "list" => ok(&self.toolchains.clone()),
                "components" => ok(&self.components.clone()),
                "targets" => ok(&self.targets.clone()),
                "install" if self.installs => {
                    self.toolchains = "1.100.0-aarch64-apple-darwin\n".into();
                    self.components =
                        "rustc-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\nrustfmt-aarch64-apple-darwin\n".into();
                    self.targets = args
                        .windows(2)
                        .filter(|w| w[0] == "-t")
                        .map(|w| format!("{}\n", w[1]))
                        .collect();
                    ok("")
                }
                _ => Ok(Ran {
                    ok: false,
                    text: String::new(),
                }),
            }
        }
    }

    fn the_pin() -> Pin {
        pin("[toolchain]\nchannel = \"1.100.0\"\n")
            .unwrap()
            .unwrap()
    }

    #[test]
    fn a_warm_toolchain_is_only_looked_at() {
        let mut fake = Fake::warm();
        let got = provision(&the_pin(), &mut |l, a| fake.run(l, a));
        assert_eq!(got, Ok(Provisioned::Warm));
        assert!(
            fake.calls.iter().all(|c| c[1] != "install"),
            "{:?}",
            fake.calls
        );
    }

    #[test]
    fn a_missing_pin_is_installed_once_with_only_the_pins_names() {
        let mut fake = Fake::warm();
        fake.toolchains = "stable-aarch64-apple-darwin (default)\n".into();
        fake.components.clear();
        let got = provision(&the_pin(), &mut |l, a| fake.run(l, a));
        assert_eq!(got, Ok(Provisioned::Installed));
        let installs: Vec<_> = fake.calls.iter().filter(|c| c[1] == "install").collect();
        assert_eq!(installs.len(), 1);
        assert_eq!(
            installs[0],
            &[
                "toolchain",
                "install",
                "1.100.0",
                "--profile",
                "minimal",
                "--no-self-update",
                "-c",
                "clippy",
                "-c",
                "rustfmt"
            ]
        );
        // The components of an uninstalled toolchain were never asked for.
        assert_eq!(fake.calls[0], ["toolchain", "list"]);
        assert_eq!(fake.calls[1][1], "install");
    }

    #[test]
    fn an_installed_toolchain_missing_a_component_or_target_is_completed() {
        let mut fake = Fake::warm();
        fake.components = "rustc-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\n".into();
        assert_eq!(
            provision(&the_pin(), &mut |l, a| fake.run(l, a)),
            Ok(Provisioned::Installed)
        );
        let mut with_target =
            pin("[toolchain]\nchannel = \"1.100.0\"\ntargets = [\"wasm32-unknown-unknown\"]\n")
                .unwrap()
                .unwrap();
        let mut fake = Fake::warm();
        assert_eq!(
            provision(&with_target, &mut |l, a| fake.run(l, a)),
            Ok(Provisioned::Installed)
        );
        fake.targets = "wasm32-unknown-unknown\n".into();
        assert_eq!(
            provision(&with_target, &mut |l, a| fake.run(l, a)),
            Ok(Provisioned::Warm)
        );
        with_target.targets.clear();
    }

    /// BUILD-19: the default a rustup home names is read from its settings, never by
    /// running rustup; a name of an unexpected form is none.
    #[test]
    fn a_rustup_homes_default_is_read_from_its_settings() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(default_toolchain(dir.path()), None);
        let settings = dir.path().join("settings.toml");
        for (text, want) in [
            (
                "default_toolchain = \"stable-aarch64-apple-darwin\"\n",
                Some("stable-aarch64-apple-darwin"),
            ),
            (
                "version = \"12\"\ndefault_toolchain = \"1.92.0-x86_64-unknown-linux-gnu\"\n",
                Some("1.92.0-x86_64-unknown-linux-gnu"),
            ),
            (
                "default_toolchain = \"nightly-2026-11-01\"\n",
                Some("nightly-2026-11-01"),
            ),
            ("default_toolchain = \"../../elsewhere\"\n", None),
            ("default_toolchain = \"my-custom\"\n", None),
            ("profile = \"minimal\"\n", None),
            ("not toml", None),
        ] {
            std::fs::write(&settings, text).unwrap();
            assert_eq!(default_toolchain(dir.path()).as_deref(), want, "{text}");
        }
        // A refusal names why there is none.
        let why = |text: Option<&str>| {
            match text {
                Some(t) => std::fs::write(&settings, t).unwrap(),
                None => {
                    let _ = std::fs::remove_file(&settings);
                }
            }
            host_default(dir.path()).unwrap_err()
        };
        assert!(why(None).contains("settings.toml: "), "{}", why(None));
        assert!(why(Some("[x")).contains("is not TOML"));
        assert!(why(Some("version = \"12\"\n")).contains("has no default_toolchain"));
        assert!(why(Some("default_toolchain = \"my-custom\"\n")).contains("names \"my-custom\""));
        std::fs::write(&settings, "default_toolchain = \"stable\"\n").unwrap();
        assert_eq!(host_default(dir.path()).unwrap(), "stable");
        assert!(default_channel_ok("1.92.0") && default_channel_ok("stable"));
        assert!(!default_channel_ok("stable-x86_64-unknown-linux-gnu"));
        assert!(!default_channel_ok("--force"));
    }

    /// hgl-ai#778 r5 7237: a default the host names by its channel (`RUSTUP_TOOLCHAIN=
    /// stable`) or in full is the toolchain provisioning installed under its full name; another
    /// channel or host is not.
    #[test]
    fn a_host_default_named_short_or_in_full_is_the_provisioned_one() {
        let named = "stable-aarch64-apple-darwin";
        for host in ["stable", "stable-aarch64-apple-darwin"] {
            assert!(toolchain_listed(named, host), "{host}");
        }
        assert!(toolchain_listed("1.100.1-aarch64-apple-darwin", "1.100.1"));
        assert!(toolchain_listed(
            "nightly-2026-11-01-aarch64-apple-darwin",
            "nightly-2026-11-01"
        ));
        for other in ["beta", "stable-x86_64-apple-darwin", "1.100", "stabl"] {
            assert!(!toolchain_listed(named, other), "{other}");
        }
    }

    #[test]
    fn a_failed_or_incomplete_install_is_named() {
        let mut fake = Fake::warm();
        fake.toolchains.clear();
        fake.installs = false;
        let err = provision(&the_pin(), &mut |l, a| fake.run(l, a)).unwrap_err();
        assert!(
            err.msg
                .contains("could not install the pinned toolchain 1.100.0"),
            "{err:?}"
        );
        // An install that reports success but leaves the pin absent.
        let mut empty = |label: &str, _: &[String]| -> Result<Ran, String> {
            Ok(Ran {
                ok: label == "install",
                text: String::new(),
            })
        };
        let err = provision(&the_pin(), &mut empty).unwrap_err();
        assert!(err.msg.contains("incomplete"), "{err:?}");
        assert_eq!(err.label, Some("list"));
    }

    /// hgl-ai#1525: a rustup proxy and no rustup home for the builder account names
    /// `RUSTUP_HOME`, its `.rustup` fallback under the account's home, and the account to
    /// set it for, as the fetch diagnostic does. No process starts: the error is decided
    /// at planning.
    #[test]
    fn a_rustup_proxy_without_a_home_names_rustup_home() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let rustup = bin.join("rustup");
        std::fs::write(&rustup, "#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink("rustup", bin.join("cargo")).unwrap();
        let cargo = bin.join("cargo");
        let src = d.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.100.0\"\n",
        )
        .unwrap();
        let path = bin.into_os_string();
        let e = Ensure {
            src: &src,
            cargo: Some(&cargo),
            home: d.path(),
            rustup_home: None,
            path: &path,
            root: d.path(),
            lock: d.path(),
            log_dir: d.path(),
            launcher: &Launcher::unrecorded(),
        };
        let err = ensure(&e, &Cancel::default()).unwrap_err();
        assert_eq!(
            err,
            "cargo is a rustup proxy with no usable rustup home for the builder account. \
             Set RUSTUP_HOME to the builder account's rustup directory (the default is .rustup \
             under the account's home)"
        );
    }
}

/// Real processes: the builder's own rustup invocations, with a scripted `rustup` (a
/// stateful stand-in) on the builder's `PATH`.
#[cfg(all(test, feature = "integration"))]
mod live {
    use super::*;
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const RUSTUP: &str = r#"#!/bin/sh
echo "$PWD|$HOME|$RUSTUP_AUTO_INSTALL|$*" >> "$RUSTUP_HOME/calls"
case "$1 $2" in
"toolchain list") cat "$RUSTUP_HOME/list" 2>/dev/null; exit 0;;
"toolchain install") [ -e "$RUSTUP_HOME/fail" ] && { echo "install refused" >&2; exit 1; }; case "$3" in *-apple-darwin) t=$3;; *) t=$3-aarch64-apple-darwin;; esac; echo "$t" > "$RUSTUP_HOME/list"
  printf 'rustc-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\nrustfmt-aarch64-apple-darwin\n' > "$RUSTUP_HOME/comps"; exit 0;;
"component list") cat "$RUSTUP_HOME/comps"; exit 0;;
esac
case "$1" in
default) [ -e "$RUSTUP_HOME/lock-seen" ] || ls -a "$RUSTUP_HOME" > "$RUSTUP_HOME/lock-seen"
  echo "default_toolchain = \"$2-aarch64-apple-darwin\"" > "$RUSTUP_HOME/settings.toml"; exit 0;;
esac
exit 1
"#;

    struct Builder {
        dir: tempfile::TempDir,
        path: OsString,
        cargo: PathBuf,
    }

    impl Builder {
        fn new() -> Builder {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            for d in ["bin", "home", "rustup", "root", "logs", "src"] {
                fs::create_dir_all(dir.path().join(d)).unwrap();
            }
            let rustup = bin.join("rustup");
            fs::write(&rustup, RUSTUP).unwrap();
            fs::set_permissions(&rustup, fs::Permissions::from_mode(0o755)).unwrap();
            // rustup-init's proxy: a link to rustup.
            std::os::unix::fs::symlink("rustup", bin.join("cargo")).unwrap();
            Builder {
                cargo: bin.join("cargo"),
                path: bin.into_os_string(),
                dir,
            }
        }

        fn pin(&self, text: &str) {
            fs::write(self.dir.path().join("src/rust-toolchain.toml"), text).unwrap();
        }

        fn ensure(&self) -> Result<(), String> {
            let d = self.dir.path();
            let e = Ensure {
                src: &d.join("src"),
                cargo: Some(&self.cargo),
                home: &d.join("home"),
                rustup_home: Some(&d.join("rustup")),
                path: &self.path,
                root: &d.join("root"),
                lock: &d.join("root/rustup-toolchain.lock"),
                log_dir: &d.join("logs"),
                launcher: &Launcher::unrecorded(),
            };
            ensure(&e, &Cancel::default())
        }

        fn provision(&self, root: &Path, channel: &str) -> Result<String, String> {
            let d = self.dir.path();
            fs::create_dir_all(root).unwrap();
            let p = Provision {
                rustup: &d.join("bin/rustup"),
                home: &d.join("home"),
                rustup_home: root,
                channel,
                host: None,
                launcher: &Launcher::unrecorded(),
            };
            provision_default(&p, &Cancel::default())
        }

        fn calls(&self) -> Vec<String> {
            fs::read_to_string(self.dir.path().join("rustup/calls"))
                .unwrap_or_default()
                .lines()
                .map(String::from)
                .collect()
        }
    }

    /// hgl-ai#703: a pin that is not installed is installed by the builder, once; the
    /// next build finds it and runs rustup only to look. Each call runs unconfined from
    /// the cache root, with the builder's home and no auto-install.
    #[test]
    fn a_missing_pin_is_installed_once_and_a_warm_one_is_not() {
        let b = Builder::new();
        b.pin("[toolchain]\nchannel = \"1.100.0\"\ncomponents = [\"rustfmt\", \"clippy\"]\n");
        b.ensure().unwrap();
        let calls = b.calls();
        let installs: Vec<_> = calls
            .iter()
            .filter(|c| c.contains("|toolchain install"))
            .collect();
        assert_eq!(installs.len(), 1, "{calls:?}");
        assert!(installs[0].ends_with(
            "toolchain install 1.100.0 --profile minimal --no-self-update -c clippy -c rustfmt"
        ));
        let root = b.dir.path().join("root").canonicalize().unwrap();
        let home = b.dir.path().join("home");
        for c in &calls {
            assert!(
                c.starts_with(&format!("{}|{}|0|", root.display(), home.display())),
                "{c}"
            );
        }
        assert!(b.dir.path().join("logs/rustup-install.log").exists());
        let before = b.calls().len();
        b.ensure().unwrap();
        let after = b.calls();
        assert_eq!(after.len(), before + 2, "{after:?}");
        assert_eq!(
            after
                .iter()
                .filter(|c| c.contains("|toolchain install"))
                .count(),
            1
        );
    }

    /// A refused install stops the build and names the log of that invocation, which
    /// holds rustup's own words and which `build log` reads.
    #[test]
    fn a_refused_install_names_its_own_log() {
        let b = Builder::new();
        b.pin("[toolchain]\nchannel = \"1.100.0\"\n");
        fs::write(b.dir.path().join("rustup/fail"), "").unwrap();
        let err = b.ensure().unwrap_err();
        assert!(err.ends_with("(log: rustup-install.log)"), "{err}");
        assert!(is_log("rustup-install.log"));
        let log = fs::read_to_string(b.dir.path().join("logs/rustup-install.log")).unwrap();
        assert!(log.contains("install refused"), "{log}");
    }

    /// A pin the builder will not name to rustup stops the build, named, and rustup is
    /// not run; a checkout with no pin runs nothing.
    #[test]
    fn an_unsupported_pin_stops_and_no_pin_runs_nothing() {
        let b = Builder::new();
        b.pin("[toolchain]\nchannel = \"stable --force\"\n");
        let err = b.ensure().unwrap_err();
        assert!(err.contains("channel is not"), "{err}");
        fs::remove_file(b.dir.path().join("src/rust-toolchain.toml")).unwrap();
        b.ensure().unwrap();
        assert!(b.calls().is_empty(), "{:?}", b.calls());
    }

    /// hgl-ai#4539: without rustup the Rust on `PATH` must be what the checkout names. One
    /// that is not, or does not run, ends the build with both versions and the repair.
    #[test]
    fn without_rustup_the_rustc_on_path_is_what_the_checkout_names() {
        let mut b = Builder::new();
        let d = b.dir.path().to_owned();
        let bin = d.join("home/toolchain/bin");
        fs::create_dir_all(&bin).unwrap();
        let program = |name: &str, text: &str, mode| {
            fs::write(bin.join(name), text).unwrap();
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(mode)).unwrap();
        };
        // It says where it ran: not in the checkout, whose files are untrusted.
        let rustc = |release: &str| {
            let ran = d.join("ran");
            format!(
                "#!/bin/sh\n[ \"$*\" = -vV ] || exit 9\npwd > '{}'\necho 'release: {release}'\n",
                ran.display()
            )
        };
        program("cargo", "#!/bin/sh\n", 0o755);
        // The rustup of the fixture is on PATH too, and this Cargo is not its proxy.
        b.path = std::env::join_paths([&bin, &d.join("bin")]).unwrap();
        b.cargo = bin.join("cargo");

        b.pin("[toolchain]\nchannel = \"1.100\"\n");
        program("rustc", &rustc("1.100.2"), 0o755);
        b.ensure().unwrap();
        let ran = fs::read_to_string(d.join("ran")).unwrap();
        let root = d.join("root").canonicalize().unwrap();
        assert_eq!(Path::new(ran.trim()).canonicalize().unwrap(), root);

        program("rustc", &rustc("1.99.0"), 0o755);
        let err = b.ensure().unwrap_err();
        for part in ["names Rust 1.100,", "is 1.99.0.", "the operator puts"] {
            assert!(err.contains(part), "{part}: {err}");
        }

        for (text, mode) in [("#!/bin/sh\nexit 1\n", 0o755), (&*rustc("1.100.2"), 0o644)] {
            program("rustc", text, mode);
            let err = b.ensure().unwrap_err();
            for part in [
                "names Rust 1.100,",
                "(log: rustc-version.log)",
                "the operator puts",
            ] {
                assert!(err.contains(part), "{part}: {err}");
            }
        }
        fs::remove_file(bin.join("rustc")).unwrap();
        let err = b.ensure().unwrap_err();
        assert!(err.contains("no rustc on the builder's PATH"), "{err}");

        // A checkout that names none is as before, whatever is on PATH.
        fs::remove_file(d.join("src/rust-toolchain.toml")).unwrap();
        b.ensure().unwrap();
        assert!(b.calls().is_empty(), "{:?}", b.calls());
    }

    /// BUILD-19: a lane's new rustup home gets its default before the lane takes a job:
    /// the channel with the base components, installed and set there, under the root's
    /// own lock. A root that names a default is left alone; a failed install is named.
    #[test]
    fn a_new_toolchain_root_is_provisioned_with_its_default() {
        let b = Builder::new();
        let root = b.dir.path().join("lane/toolchain.3");
        let named = b.provision(&root, "1.92.0").unwrap();
        assert_eq!(named, "1.92.0-aarch64-apple-darwin");
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        let calls: Vec<&str> = calls
            .lines()
            .map(|l| l.rsplit('|').next().unwrap())
            .collect();
        assert_eq!(
            calls,
            [
                "toolchain list",
                "toolchain install 1.92.0 --profile minimal --no-self-update -c clippy -c rustfmt",
                "toolchain list",
                "component list --installed --toolchain 1.92.0",
                "default 1.92.0",
            ]
        );
        let seen = fs::read_to_string(root.join("lock-seen")).unwrap();
        assert!(
            seen.lines().any(|l| l == INSTALL_LOCK),
            "the lock is inside the root: {seen}"
        );
        // Provisioned: its components are looked at, nothing is installed again.
        assert_eq!(b.provision(&root, "1.92.0").unwrap(), named);
        let installs = || {
            fs::read_to_string(root.join("calls"))
                .unwrap()
                .lines()
                .filter(|l| l.contains("toolchain install"))
                .count()
        };
        assert_eq!(installs(), 1);
        // A named default missing a base component is completed (hgl-ai#778 r3 7180 F3).
        fs::write(
            root.join("comps"),
            "rustc-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\n",
        )
        .unwrap();
        assert_eq!(b.provision(&root, "1.92.0").unwrap(), named);
        assert_eq!(installs(), 2);
        let failing = b.dir.path().join("lane/toolchain.4");
        fs::create_dir_all(&failing).unwrap();
        fs::write(failing.join("fail"), "").unwrap();
        let err = b.provision(&failing, "1.92.0").unwrap_err();
        assert!(
            err.contains("could not provision 1.92.0") && err.contains("rustup-install.log"),
            "{err}"
        );
        assert_eq!(default_toolchain(&failing), None);
    }
}
