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
    /// The fetch cache's root: rustup's working directory, and the lock's directory.
    pub root: &'a Path,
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
        "cargo is a rustup proxy, and no rustup home resolves (RUSTUP_HOME, else ~/.rustup)"
            .to_owned()
    })?;
    let _lock = lock(&root.join("rustup-toolchain.lock"), cancel)?;
    let mut run = |label: &str, args: &[String]| -> Result<Ran, String> {
        let vars = [
            ("HOME", home.as_os_str().to_owned()),
            ("RUSTUP_HOME", rustup_home.as_os_str().to_owned()),
            ("RUSTUP_AUTO_INSTALL", "0".into()),
        ];
        let mut cmd = hgl_ai_seatbelt::fetch_env::command(&rustup, root, &vars);
        cmd.args(args);
        let time = if label == "install" {
            INSTALL_TIME
        } else {
            QUERY_TIME
        };
        let log = log_dir.join(format!("rustup-{label}.log"));
        // What the installer writes: the rustup home, and the lock's directory.
        let launch = launcher
            .start("toolchain", &[rustup_home, root])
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
            tracing::warn!(log = %log.display(), "the pinned toolchain's install failed");
        }
        Ok(Ran { ok, text })
    };
    let how = provision(&pin, &mut run).map_err(|f| match f.label {
        Some(label) => format!("{} (log: rustup-{label}.log)", f.msg),
        None => f.msg,
    })?;
    tracing::info!(channel = %pin.channel, ?how, "the pinned Rust toolchain");
    Ok(())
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
"toolchain install") [ -e "$RUSTUP_HOME/fail" ] && { echo "install refused" >&2; exit 1; }; echo "$3-aarch64-apple-darwin" > "$RUSTUP_HOME/list"
  printf 'rustc-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\nrustfmt-aarch64-apple-darwin\n' > "$RUSTUP_HOME/comps"; exit 0;;
"component list") cat "$RUSTUP_HOME/comps"; exit 0;;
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
                log_dir: &d.join("logs"),
                launcher: &Launcher::unrecorded(),
            };
            ensure(&e, &Cancel::default())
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
            log_dir: &d.join("logs"),
            launcher: &Launcher::unrecorded(),
        };
        ensure(&e, &Cancel::default()).unwrap();
        assert!(b.calls().is_empty(), "{:?}", b.calls());
    }
}
