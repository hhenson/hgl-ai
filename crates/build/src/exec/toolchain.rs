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

use std::path::Path;
use std::time::{Duration, Instant};

use hgl_ai_cap::CapSpec;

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

/// Whether `name` is the name of one of an install's logs in a build's log directory
/// (`build log` reads them: the error of a failed install names one).
pub(crate) fn is_log(name: &str) -> bool {
    name.strip_prefix("rustup-")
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
    /// The checkout.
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
/// the checkout pins none, or `cargo` is not a rustup proxy. One install at a time on a
/// builder, under a lock in `root` (the supervisor's), and each rustup invocation a
/// capped child with its output in `log_dir`.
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
    let Some(rustup) = hgl_ai_seatbelt::fetch_env::rustup_proxy(cargo, path) else {
        return Ok(());
    };
    let Some(pin) = read_pin(src)? else {
        return Ok(());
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

/// How the builder runs rustup on one rustup home: each invocation a recorded, capped
/// child, its output in `log_dir`.
struct RustupRun<'a> {
    rustup: &'a Path,
    home: &'a Path,
    rustup_home: &'a Path,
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
        let mut cmd = hgl_ai_seatbelt::fetch_env::command(program, self.cwd, &vars);
        cmd.args(args);
        let time = if matches!(label, "install" | "default" | "seed" | "seed-copy") {
            INSTALL_TIME
        } else {
            QUERY_TIME
        };
        let log = self.log_dir.join(format!("rustup-{label}.log"));
        // What the installer writes: the rustup home (its lock is inside a lane's own).
        let launch = self
            .launcher
            .start("toolchain", &[self.rustup_home, self.cwd])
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
            hgl_ai_proto::redact::single_line(name, 64)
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
    match hgl_ai_seatbelt::remove_at(&dir, &name) {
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
    fn the_install_logs_are_four_fixed_names() {
        for name in ["list", "components", "targets", "install"] {
            assert!(is_log(&format!("rustup-{name}.log")), "{name}");
        }
        for name in [
            "rustup-other.log",
            "rustup-install.log.bak",
            "rustup-.log",
            "rustup-*.log",
            "../rustup-install.log",
            "fetch-cargo.log",
        ] {
            assert!(!is_log(name), "{name}");
        }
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
#[cfg(all(test, feature = "integration-tests"))]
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
                path: bin.clone().into_os_string(),
                dir,
            }
        }

        fn pin(&self, text: &str) {
            fs::write(self.dir.path().join("src/rust-toolchain.toml"), text).unwrap();
        }

        fn ensure(&self) -> Result<(), String> {
            let d = self.dir.path();
            let cargo = d.join("bin/cargo");
            let e = Ensure {
                src: &d.join("src"),
                cargo: Some(&cargo),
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
    /// not run; a checkout with no pin, or a cargo that is not rustup's, runs nothing.
    #[test]
    fn an_unsupported_pin_stops_and_no_pin_runs_nothing() {
        let b = Builder::new();
        b.pin("[toolchain]\nchannel = \"stable --force\"\n");
        let err = b.ensure().unwrap_err();
        assert!(err.contains("channel is not"), "{err}");
        fs::remove_file(b.dir.path().join("src/rust-toolchain.toml")).unwrap();
        b.ensure().unwrap();
        b.pin("[toolchain]\nchannel = \"1.100.0\"\n");
        let d = b.dir.path();
        let other = d.join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("cargo"), "#!/bin/sh\n").unwrap();
        let e = Ensure {
            src: &d.join("src"),
            cargo: Some(&other.join("cargo")),
            home: &d.join("home"),
            rustup_home: Some(&d.join("rustup")),
            path: &b.path,
            root: &d.join("root"),
            lock: &d.join("root/rustup-toolchain.lock"),
            log_dir: &d.join("logs"),
            launcher: &Launcher::unrecorded(),
        };
        ensure(&e, &Cancel::default()).unwrap();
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

    /// BUILD-20 on a profiled macOS builder (docs/build.md §2b, hgl-ai#778): real
    /// Seatbelt profiles and the real rustup. Needs rustup's `cargo` on `PATH` with a
    /// default toolchain in this account's rustup home, and the network
    /// for the interrupted install. A former holder is this binary again, killed.
    ///
    /// Native only, as the builder account outside any Seatbelt profile (as the builder
    /// service runs): profiles do not nest, and a confined process may not read or
    /// signal a process that is not its child. Run as that account:
    /// `cargo test -p hgl-ai-build --features integration-tests --lib exec::toolchain::live::mac -- --include-ignored`.
    #[cfg(target_os = "macos")]
    mod mac {
        use super::*;
        use crate::exec::local::{FetchChild, Local};
        use crate::exec::{Executor, StepSpec, Workspace};
        use hgl_ai_cap::Method;
        use std::path::PathBuf;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        const HELPER: &str = "HGL_AI_MAC_TAKEOVER";
        const HELPER_ROOT: &str = "HGL_AI_MAC_TAKEOVER_ROOT";
        const WATCHDOG: Duration = Duration::from_secs(180);

        fn home() -> PathBuf {
            hgl_ai_seatbelt::service_home().unwrap()
        }

        /// The account's default toolchain: the fallback a lane copies.
        /// Whether a provisioned default is the host's: the same toolchain, whether the host
        /// names it by its channel (`RUSTUP_TOOLCHAIN=stable`) or in full.
        fn is_host_default(named: &str) -> bool {
            toolchain_listed(named, &host_default())
        }

        /// As the lane reads it (`Local::provision`): `RUSTUP_TOOLCHAIN`, else what the
        /// rustup home's settings name.
        fn host_default() -> String {
            if let Some(t) = std::env::var("RUSTUP_TOOLCHAIN")
                .ok()
                .filter(|t| toolchain_name_ok(t))
            {
                return t;
            }
            let host = hgl_ai_seatbelt::fetch_env::rustup_home(&home())
                .expect("prerequisite: a rustup home");
            default_toolchain(&host).expect(
                "prerequisite: a default toolchain (RUSTUP_TOOLCHAIN or the rustup home's settings)",
            )
        }

        /// The channel a toolchain name is of (`stable-aarch64-apple-darwin`: `stable`).
        fn channel_of(name: &str) -> String {
            let parts: Vec<&str> = name.split('-').collect();
            (1..=parts.len())
                .map(|i| parts[..i].join("-"))
                .find(|c| channel_ok(c) && toolchain_listed(name, c))
                .expect("a channel")
        }

        /// The built `hgl-ai` the lane's Seatbelt fetch probe runs its observer as
        /// (`HGL_AI_TEST_HGL_AI_BIN`): this test binary is not `hgl-ai`.
        fn hgl_ai() -> Option<PathBuf> {
            std::env::var_os("HGL_AI_TEST_HGL_AI_BIN").map(PathBuf::from)
        }

        /// What a native case needs before it starts.
        fn native() {
            let exe = hgl_ai().expect(
                "set HGL_AI_TEST_HGL_AI_BIN to the built hgl-ai (cargo build -p hgl-ai --locked): \
                 a profiled lane's takeover runs the Seatbelt fetch probe, whose observer is hgl-ai",
            );
            assert!(exe.is_file(), "{}: no such file", exe.display());
        }

        fn lane(root: &Path, default: Option<String>) -> Local {
            let local = Local::new(root.to_path_buf(), Default::default(), Default::default())
                .require_seatbelt(true)
                .rust_default(default);
            match hgl_ai() {
                Some(exe) => local.probe_observer(exe),
                None => local,
            }
            .recorded_with(Method::Rlimit)
            .unwrap()
        }

        fn canonical_dir() -> (tempfile::TempDir, PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            (dir, root)
        }

        /// A job of `local`'s generation whose checkout is unpinned: a `Cargo.lock`, no
        /// `rust-toolchain`.
        fn unpinned_job(local: &Local, id: &str) -> Workspace {
            let job = local.jobs_dir().join(id);
            let src = job.join("src");
            for d in [src.join("src"), job.join("build"), job.join("tmp")] {
                fs::create_dir_all(d).unwrap();
            }
            fs::write(
                src.join("Cargo.toml"),
                "[package]\nname = \"unpinned\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
            fs::write(
                src.join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"unpinned\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
            fs::write(src.join("src/lib.rs"), "").unwrap();
            Workspace {
                src: src.display().to_string(),
                build: job.join("build").display().to_string(),
                tmp: job.join("tmp").display().to_string(),
                job: Some(job.display().to_string()),
                clone: None,
                base_sha: None,
                slot: false,
            }
        }

        fn step(script: &str) -> StepSpec {
            StepSpec {
                cxx_seed: None,
                limit_slice: false,
                track_profile: false,
                slice: Default::default(),
                scratch: None,
                cargo: None,
                name: "s".into(),
                script: script.into(),
                cwd: ".".into(),
                env: Vec::new(),
                mem_bytes: 4 << 30,
                time: Duration::from_secs(600),
                address_limit: false,
                macos_debug: false,
            }
        }

        fn until(what: &str, mut f: impl FnMut() -> bool) {
            let end = Instant::now() + WATCHDOG;
            while !f() {
                assert!(Instant::now() < end, "waited too long for {what}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        fn alive(pid: u32) -> bool {
            hgl_ai_cap::procs::get(pid).is_some_and(|p| !p.zombie)
        }

        fn pid_in(file: &Path) -> u32 {
            until(&file.display().to_string(), || {
                fs::read_to_string(file).is_ok_and(|t| t.trim().parse::<u32>().is_ok())
            });
            fs::read_to_string(file).unwrap().trim().parse().unwrap()
        }

        fn records(root: &Path, what: &str) -> usize {
            fs::read_dir(root.join("records"))
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                        .filter(|e| {
                            fs::read_to_string(e.path())
                                .is_ok_and(|t| t.contains(&format!("\"what\":\"{what}\"")))
                        })
                        .count()
                })
                .unwrap_or(0)
        }

        /// A former holder and where its output goes.
        struct Holder {
            child: std::process::Child,
            log: PathBuf,
        }

        impl Holder {
            /// Until `f` holds, failing at once, with its output, if the holder ended.
            fn until(&mut self, what: &str, mut f: impl FnMut() -> bool) {
                let end = Instant::now() + WATCHDOG;
                while !f() {
                    if let Ok(Some(status)) = self.child.try_wait() {
                        panic!(
                            "the former holder ended ({status}) before {what}: {}",
                            fs::read_to_string(&self.log).unwrap_or_default()
                        );
                    }
                    assert!(Instant::now() < end, "waited too long for {what}");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }

            fn kill(mut self) {
                self.child.kill().unwrap();
                self.child.wait().unwrap();
            }
        }

        fn former_holder(mode: &str, root: &Path, envs: &[(&str, &str)]) -> Holder {
            fs::create_dir_all(root.parent().unwrap()).unwrap();
            let log = root.with_extension("holder.log");
            let out = fs::File::create(&log).unwrap();
            let mut c = Command::new(std::env::current_exe().unwrap());
            c.args([
                "--exact",
                "exec::toolchain::live::mac::helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(HELPER, mode)
            .env(HELPER_ROOT, root)
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out);
            for (k, v) in envs {
                c.env(k, v);
            }
            Holder {
                child: c.spawn().unwrap(),
                log,
            }
        }

        /// What [`former_holder`] runs; nothing in an ordinary run.
        #[test]
        fn helper() {
            let Ok(mode) = std::env::var(HELPER) else {
                return;
            };
            let root = PathBuf::from(std::env::var_os(HELPER_ROOT).unwrap());
            match mode.as_str() {
                // Its new rustup home provisioned with a channel the host lacks: an install
                // from the network, cut off.
                "install" => {
                    let channel = std::env::var("HGL_AI_MAC_CHANNEL").unwrap();
                    let r = lane(&root, Some(channel)).take_over(&Cancel::default());
                    panic!("the install ended: {r:?}");
                }
                // A fetch child under the fetch profile that leaves a worker out of its
                // session, then waits; cut off.
                "fetch" => {
                    let local = lane(&root, None);
                    if let Err(e) = local.take_over(&Cancel::default()) {
                        panic!("the former holder's takeover: {e:?}");
                    }
                    let ws = unpinned_job(&local, "20261207-000000-000101");
                    let layout = local.fetch_layout().unwrap();
                    let run = hgl_ai_seatbelt::new_run_dir(&layout).unwrap();
                    fs::write(root.join("run.path"), run.display().to_string()).unwrap();
                    // macOS has no `setsid` command: the built hgl-ai's remote helper starts
                    // the session, from a copy the profile can read.
                    fs::copy(hgl_ai().unwrap(), run.join("hgl-ai")).unwrap();
                    let mut cmd = Command::new("/bin/sh");
                    cmd.arg("-c")
                        .arg(concat!(
                            "echo $$ > leader; ",
                            "./hgl-ai __remote-helper session /bin/sh -c ",
                            "'echo $$ > worker; while [ ! -e go ]; do sleep 0.1; done; echo late > out' ",
                            ">/dev/null 2>&1 & exec /bin/sleep 600"
                        ))
                        .current_dir(&run);
                    let rustup_home = local.toolchain_dir().and_then(|d| d.canonicalize().ok());
                    let child = FetchChild {
                        home: &home(),
                        src: Path::new(&ws.src),
                        layout: &layout,
                        run: &run,
                        rustup_home: rustup_home.as_deref(),
                    };
                    let log = root.join("fetch.log");
                    let r = local.fetch_child(&child, &cmd, &log, &Cancel::default());
                    panic!(
                        "the fetch child ended: {r:?}: {}",
                        fs::read_to_string(&log).unwrap_or_default()
                    );
                }
                other => panic!("no helper mode {other}"),
            }
        }

        /// The first step of a fresh lane: its rustup home is the lane's, `rustup which`
        /// resolves inside it.
        fn first_step_in(local: &Local, ws: &Workspace, log: &Path) -> PathBuf {
            let toolchain = local.toolchain_dir().unwrap().canonicalize().unwrap();
            let r = local.run_step(
                ws,
                &step("rustup which rustc && echo \"$RUSTUP_HOME\" && rustc --version"),
                log,
                &Cancel::default(),
            );
            let said = fs::read_to_string(log).unwrap_or_default();
            assert_eq!(r.exit, Some(0), "{r:?}: {said}");
            let mut lines = said.lines();
            let rustc = PathBuf::from(lines.next().unwrap_or_default());
            assert!(rustc.starts_with(&toolchain), "{said}");
            assert_eq!(
                lines.next().map(Path::new),
                Some(toolchain.as_path()),
                "{said}"
            );
            toolchain
        }

        /// An unpinned checkout on a fresh toolchain root, through the profiled fetch and
        /// the first step, with the provisioned default: configured, or the host's.
        fn unpinned_checkout_on_a_fresh_root(default: Option<String>) {
            let (_dir, root) = canonical_dir();
            let local = lane(&root.join("builder"), default.clone());
            let t = local.take_over(&Cancel::default()).unwrap();
            assert!(t.replaced, "{t:?}");
            let toolchain = local.toolchain_dir().unwrap();
            let named = default_toolchain(&toolchain).expect("provisioned");
            if let Some(channel) = &default {
                assert!(toolchain_listed(&named, channel), "{named} is {channel}");
            } else {
                assert!(is_host_default(&named), "{named} is {}", host_default());
            }
            assert!(
                toolchain.join(INSTALL_LOCK).exists(),
                "its lock is inside it"
            );
            let ws = unpinned_job(&local, "20261207-000000-000102");
            let logs = root.join("logs");
            fs::create_dir_all(&logs).unwrap();
            local
                .fetch_dependencies(&ws, None, &[], &logs, &Cancel::default())
                .unwrap();
            assert!(local.fetch_dir().unwrap().join("cargo").is_dir());
            first_step_in(&local, &ws, &root.join("step.log"));
        }

        #[test]
        #[ignore = "native: run as the builder account outside any Seatbelt profile"]
        fn an_unpinned_checkout_runs_on_the_host_default_copied_into_a_fresh_root() {
            native();
            unpinned_checkout_on_a_fresh_root(None);
        }

        #[test]
        #[ignore = "native: run as the builder account outside any Seatbelt profile"]
        fn an_unpinned_checkout_runs_on_the_configured_default_in_a_fresh_root() {
            native();
            unpinned_checkout_on_a_fresh_root(Some(channel_of(&host_default())));
        }

        /// A takeover during the installation of a lane's toolchain: the successor kills
        /// it, provisions another `toolchain.<n>` under that root's own lock, and its first
        /// step runs that root's toolchain; cleanup deletes the interrupted root.
        #[test]
        #[ignore = "native: run as the builder account outside any Seatbelt profile"]
        fn a_takeover_during_an_install_provisions_another_root() {
            native();
            let (_dir, root) = canonical_dir();
            let root = root.join("builder");
            let host = hgl_ai_seatbelt::fetch_env::rustup_home(&home()).unwrap();
            let channel = ["1.70.0", "1.69.0", "1.68.2"]
                .into_iter()
                .find(|c| installed_in(&host, c).is_none())
                .expect("a channel the host lacks");
            let mut holder = former_holder("install", &root, &[("HGL_AI_MAC_CHANNEL", channel)]);
            holder.until("the install's record", || records(&root, "toolchain") >= 1);
            holder.kill();
            let interrupted = Local::new(root.clone(), Default::default(), Default::default())
                .recorded_with(Method::Rlimit)
                .unwrap();
            let old = interrupted.toolchain_dir().unwrap();
            drop(interrupted);
            assert_eq!(default_toolchain(&old), None, "interrupted");

            let successor = lane(&root, None);
            let t = successor.take_over(&Cancel::default()).unwrap();
            assert!(t.replaced && t.killed >= 1, "{t:?}");
            assert_eq!(records(&root, "toolchain"), 0);
            let new = successor.toolchain_dir().unwrap();
            assert_ne!(new, old);
            assert!(new.join(INSTALL_LOCK).exists());
            let named = default_toolchain(&new).expect("provisioned");
            assert!(is_host_default(&named), "{named} is {}", host_default());
            successor.clean_all(&Default::default()).unwrap();
            assert!(!old.exists());
            let ws = unpinned_job(&successor, "20261207-000000-000103");
            first_step_in(&successor, &ws, &root.join("step.log"));
        }

        /// A fetch cut off by a takeover, having left a worker out of its session (no
        /// scan finds it): the successor fetches into another `fetch.<n>`, and the
        /// worker's late write lands in the replaced root.
        #[test]
        #[ignore = "native: run as the builder account outside any Seatbelt profile"]
        fn a_cut_off_fetch_leaves_its_late_write_in_the_replaced_root() {
            native();
            let (_dir, root) = canonical_dir();
            let root = root.join("builder");
            let mut holder = former_holder("fetch", &root, &[]);
            holder.until("the run directory", || root.join("run.path").is_file());
            let run = PathBuf::from(fs::read_to_string(root.join("run.path")).unwrap());
            holder.until("the leader", || run.join("leader").is_file());
            holder.until("the worker", || run.join("worker").is_file());
            let leader = pid_in(&run.join("leader"));
            let worker = pid_in(&run.join("worker"));
            holder.until("the fetch's record", || records(&root, "fetch") == 1);
            holder.kill();
            assert!(alive(leader) && alive(worker));

            let successor = lane(&root, None);
            let t = successor.take_over(&Cancel::default()).unwrap();
            assert!(t.replaced, "{t:?}");
            assert!(!alive(leader), "the fetch is killed: {t:?}");
            assert!(alive(worker), "a worker out of the session is not found");
            let fetch = successor.fetch_dir().unwrap();
            assert!(!run.starts_with(&fetch), "another fetch.<n>");
            let layout = successor.fetch_layout().unwrap();
            fs::write(run.join("go"), "").unwrap();
            until("the late write", || run.join("out").is_file());
            assert!(layout.root.is_dir());
            let mut stack = vec![fetch.clone()];
            while let Some(d) = stack.pop() {
                for e in fs::read_dir(&d).unwrap().flatten() {
                    assert_ne!(
                        e.file_name(),
                        "out",
                        "nothing lands in the successor's root"
                    );
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        stack.push(e.path());
                    }
                }
            }
            if let Ok(p) = hgl_ai_cap::procs::Process::open(worker) {
                let _ = p.signal(libc::SIGKILL);
            }
            successor.clean_all(&Default::default()).unwrap();
            assert!(!run.exists());
        }

        /// hgl-ai#778 r3 7180 F2: a configured default with nothing in the host's rustup
        /// home: the takeover installs it, and the Seatbelt fetch probe, on the lane's own
        /// roots, passes before the lane serves; the first step runs it.
        #[test]
        #[ignore = "native: run as the builder account outside any Seatbelt profile"]
        fn a_configured_default_serves_without_a_host_default() {
            let (_dir, root) = canonical_dir();
            let empty = root.join("empty-rustup");
            fs::create_dir_all(&empty).unwrap();
            let channel = channel_of(&host_default());
            native();
            let local = Local::new(root.join("builder"), Default::default(), Default::default())
                .require_seatbelt(true)
                .probe_observer(hgl_ai().unwrap())
                .rust_default(Some(channel.clone()))
                .toolchain_host(std::env::var_os("PATH").unwrap_or_default(), Some(empty))
                .recorded_with(Method::Rlimit)
                .unwrap();
            let t = local.take_over(&Cancel::default()).unwrap();
            assert!(t.replaced, "{t:?}");
            let named = default_toolchain(&local.toolchain_dir().unwrap()).unwrap();
            assert!(toolchain_listed(&named, &channel), "{named}");
            let ws = unpinned_job(&local, "20261207-000000-000104");
            first_step_in(&local, &ws, &root.join("step.log"));
        }

        /// A session lane provisions its rustup home from the host's default at its
        /// takeover, from its installed copy where it has one: within a bound a builder's
        /// start can afford. Runs confined (no profile is applied); a failure carries the
        /// provisioning's logs.
        #[test]
        fn a_session_lane_provisions_the_hosts_default_promptly() {
            let (_dir, root) = canonical_dir();
            let local = Local::new(root.join("builder"), Default::default(), Default::default())
                .recorded_with(Method::Rlimit)
                .unwrap();
            let started = Instant::now();
            let taken = local.take_over(&Cancel::default());
            let took = started.elapsed();
            let toolchain = local.toolchain_dir().unwrap();
            let logs = || {
                let mut out = format!(
                    "RUSTUP_TOOLCHAIN={:?} host={:?} toolchains={:?}\n",
                    std::env::var("RUSTUP_TOOLCHAIN").ok(),
                    hgl_ai_seatbelt::fetch_env::rustup_home(&home()),
                    hgl_ai_seatbelt::fetch_env::rustup_home(&home())
                        .and_then(|h| fs::read_dir(h.join("toolchains")).ok())
                        .map(|rd| rd.flatten().map(|e| e.file_name()).collect::<Vec<_>>()),
                );
                if let Ok(rd) = fs::read_dir(toolchain.join(PROVISION_LOGS)) {
                    for e in rd.flatten() {
                        let text = fs::read_to_string(e.path()).unwrap_or_default();
                        out.push_str(&format!(
                            "--- {:?}\n{}\n",
                            e.file_name(),
                            text.chars().take(2000).collect::<String>()
                        ));
                    }
                }
                out
            };
            let t = taken.unwrap_or_else(|e| panic!("{e:?}\n{}", logs()));
            assert!(t.replaced, "{t:?}");
            assert!(default_toolchain(&toolchain).is_some(), "{}", logs());
            // With the host's default installed, it is copied: no install, quickly.
            let host = hgl_ai_seatbelt::fetch_env::rustup_home(&home()).unwrap();
            let default = std::env::var("RUSTUP_TOOLCHAIN")
                .ok()
                .filter(|t| toolchain_name_ok(t))
                .or_else(|| super::super::host_default(&host).ok());
            let installed = default.as_deref().and_then(|d| installed_in(&host, d));
            let downloaded = toolchain
                .join(PROVISION_LOGS)
                .join("rustup-install.log")
                .exists();
            assert!(
                installed.is_none() || (!downloaded && took < Duration::from_secs(20)),
                "default {default:?}, installed {installed:?}: provisioning took {took:?}, downloaded {downloaded}\n{}",
                logs()
            );
            assert!(
                took < Duration::from_secs(60),
                "provisioning took {took:?}\n{}",
                logs()
            );
        }

        /// hgl-ai#778 r3 7223: a profiled lane of a builder that builds no Rust
        /// (`[builder] rust = false`) serves: its rustup home is owned and left empty, and
        /// its Seatbelt fetch probe skips the Cargo canary, named.
        #[test]
        #[ignore = "native: run as the builder account outside any Seatbelt profile"]
        fn a_profiled_lane_that_builds_no_rust_serves() {
            native();
            let (_dir, root) = canonical_dir();
            let local = Local::new(root.join("builder"), Default::default(), Default::default())
                .require_seatbelt(true)
                .probe_observer(hgl_ai().unwrap())
                .rust(false)
                .recorded_with(Method::Rlimit)
                .unwrap();
            let t = local.take_over(&Cancel::default()).unwrap();
            assert!(t.replaced, "{t:?}");
            let toolchain = local.toolchain_dir().unwrap();
            assert_eq!(
                fs::read_dir(&toolchain).unwrap().count(),
                0,
                "nothing seeded"
            );
        }

        /// A profiled lane does not serve without a default to provision, nor with a
        /// toolchain root that is not its own.
        #[test]
        fn a_profiled_lane_refuses_unowned_or_unprovisioned_toolchain_state() {
            let (_dir, root) = canonical_dir();
            let path = std::env::var_os("PATH").unwrap_or_default();
            let empty = root.join("empty-rustup");
            fs::create_dir_all(&empty).unwrap();
            let e = Local::new(root.join("a"), Default::default(), Default::default())
                .require_seatbelt(true)
                .toolchain_host(path, Some(empty))
                .recorded_with(Method::Rlimit)
                .unwrap()
                .take_over(&Cancel::default())
                .unwrap_err();
            let e = format!("{e:?}");
            assert!(
                e.contains("does not serve") && e.contains("rust_default is not set"),
                "{e}"
            );
            let unowned = root.join("b");
            fs::create_dir_all(&unowned).unwrap();
            let host = hgl_ai_seatbelt::fetch_env::rustup_home(&home()).unwrap();
            std::os::unix::fs::symlink(&host, unowned.join("toolchain.2")).unwrap();
            let e = format!(
                "{:?}",
                lane(&unowned, None)
                    .take_over(&Cancel::default())
                    .unwrap_err()
            );
            assert!(e.contains("toolchain.2 is a link"), "{e}");
        }
    }
}
