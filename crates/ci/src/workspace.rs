//! Discover Cargo's unified workspace harnesses, then run the prebuilt executables.
//! Invoking Cargo separately for each harness can replace a shared binary while a
//! different harness is spawning it (hgl-ai#1335).
pub(crate) mod inventory;

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    path::{Component, Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};

use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};
use serde::Deserialize;

use crate::{common::normalize_path, select};

type Env = BTreeMap<OsString, OsString>;
type Binaries = BTreeMap<String, BTreeMap<String, PathBuf>>;

#[derive(Clone, Copy, ValueEnum)]
enum MessageFormat {
    Json,
}

#[derive(Args)]
pub(crate) struct Options {
    #[arg(long)]
    message_format: Option<MessageFormat>,
    #[arg(long)]
    verify_test_list: bool,
    /// Print the packages the changed paths in `HGL_AI_CHANGED_PATHS` (and
    /// `HGL_AI_CHANGED_ALL`, by default the same) choose, and run nothing (hgl-ai#1698).
    #[arg(long, conflicts_with_all = ["message_format", "verify_test_list"])]
    plan: bool,
}

#[derive(Deserialize)]
struct Message {
    reason: String,
}

#[derive(Clone, Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
    #[serde(default)]
    doctest: bool,
}

#[derive(Clone, Deserialize)]
struct Profile {
    test: bool,
}

#[derive(Clone, Deserialize)]
struct Artifact {
    package_id: String,
    #[serde(default)]
    manifest_path: PathBuf,
    executable: Option<PathBuf>,
    target: Target,
    profile: Profile,
    fresh: bool,
    #[serde(default)]
    features: Vec<String>,
}

#[derive(Clone)]
struct Harness {
    executable: PathBuf,
    artifact: Artifact,
}

impl Harness {
    fn kind(&self) -> &str {
        &self.artifact.target.kind[0]
    }

    fn selector(&self) -> Vec<String> {
        match self.kind() {
            "bin" | "test" | "example" | "bench" => vec![
                format!("--{}", self.kind()),
                self.artifact.target.name.clone(),
            ],
            _ => vec!["--lib".to_owned()],
        }
    }

    fn sample_key(&self) -> (bool, &str, Vec<String>) {
        (
            self.artifact.target.name != "hgl_ai_gh",
            &self.artifact.package_id,
            self.selector(),
        )
    }

    fn manifest_dir(&self) -> &Path {
        self.artifact
            .manifest_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
    }

    fn label(&self) -> String {
        let source = relative_path(&self.artifact.target.src_path, self.manifest_dir());
        match self.kind() {
            "test" | "example" | "bench" => source.display().to_string(),
            _ => format!("unittests {}", source.display()),
        }
    }

    fn order(&self) -> (usize, &str, &str, &str, &Path) {
        let name = self.artifact.target.name.as_str();
        let kind = self.kind();
        let rank = match (kind, name) {
            ("test", "users_live") => 0,
            ("lib", "hgl_ai_roles") => 1,
            ("lib", "hgl_ai_bridge") => 2,
            ("test", "bridge_cli") => 3,
            ("test", "proxy") => 4,
            ("test", "recipes") => 5,
            ("test", "build_cli") => 6,
            ("bin" | "test" | "example" | "bench", _) => 8,
            _ => 7,
        };
        let package = self.artifact.package_id.as_str();
        if rank == 8 {
            (rank, kind, name, package, &self.executable)
        } else {
            (rank, package, name, "", &self.executable)
        }
    }
}

#[derive(Default)]
struct Discovery {
    harnesses: Vec<Harness>,
    package_bins: Binaries,
    sample: Option<Harness>,
    doctests: bool,
}

fn cargo_tests() -> Command {
    let mut cargo = select::child("cargo");
    cargo.args(["test", "--workspace", "--locked"]);
    cargo
}

fn discover(root: &Path, machine: bool, out: &mut impl Write) -> Result<Option<Discovery>> {
    let format = if machine {
        "json"
    } else {
        "json-render-diagnostics"
    };
    let canonical = root.canonicalize()?;
    let mut build = cargo_tests()
        .args(["--no-run", &format!("--message-format={format}")])
        .stdout(Stdio::piped())
        .spawn()
        .context("start Cargo workspace test build")?;
    let mut reader = BufReader::new(build.stdout.take().expect("piped Cargo stdout"));
    let result = read_build(&mut reader, &canonical, machine, out);
    drop(reader);
    let status = build.wait()?;
    out.flush()?;
    let discovery = result?;
    Ok(status.success().then_some(discovery))
}

fn read_build(
    reader: &mut impl BufRead,
    root: &Path,
    machine: bool,
    out: &mut impl Write,
) -> Result<Discovery> {
    let mut discovery = Discovery::default();
    let mut seen = BTreeSet::new();
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        if machine {
            out.write_all(&line)?;
        }
        let message: Message =
            serde_json::from_slice(&line).context("read Cargo test build JSON")?;
        if message.reason == "compiler-artifact" {
            let mut artifact: Artifact =
                serde_json::from_slice(&line).context("read Cargo test artifact")?;
            if artifact.target.doctest
                && artifact
                    .manifest_path
                    .canonicalize()
                    .is_ok_and(|path| path.starts_with(root))
            {
                discovery.doctests = true;
            }
            if let Some(executable) = artifact.executable.take() {
                if !artifact.profile.test {
                    if artifact.target.kind.iter().any(|kind| kind == "bin") {
                        discovery
                            .package_bins
                            .entry(artifact.package_id)
                            .or_default()
                            .insert(artifact.target.name, executable);
                    }
                } else {
                    if artifact.target.kind.is_empty() {
                        bail!("Cargo test artifact has no target kind");
                    }
                    let harness = Harness {
                        executable,
                        artifact,
                    };
                    // Sample the reused #664 regression harness first, even if
                    // Cargo already emitted another artifact for its executable.
                    if harness.artifact.fresh
                        && discovery
                            .sample
                            .as_ref()
                            .is_none_or(|sample| harness.sample_key() < sample.sample_key())
                    {
                        discovery.sample = Some(harness.clone());
                    }
                    if seen.insert(harness.executable.clone()) {
                        discovery.harnesses.push(harness);
                    }
                }
            }
        }
        line.clear();
    }
    discovery
        .harnesses
        .sort_by(|a, b| a.order().cmp(&b.order()));
    Ok(discovery)
}

fn relative_path(path: &Path, from: &Path) -> PathBuf {
    let common = path
        .components()
        .zip(from.components())
        .take_while(|(a, b)| a == b)
        .count();
    std::iter::repeat_n(Component::ParentDir, from.components().count() - common)
        .chain(path.components().skip(common))
        .collect()
}

fn apply_cargo_env(env: &mut Env, root: &Path) -> Result<()> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Setting {
        Plain(String),
        Detailed {
            value: String,
            #[serde(default)]
            force: bool,
            #[serde(default)]
            relative: bool,
        },
    }
    #[derive(Deserialize)]
    struct CargoConfig {
        #[serde(default)]
        env: BTreeMap<String, Setting>,
    }
    let directory = root.join(".cargo");
    let config = [directory.join("config.toml"), directory.join("config")]
        .into_iter()
        .find(|file| file.is_file());
    let Some(config) = config else {
        return Ok(());
    };
    let entries: CargoConfig = toml::from_str(&fs::read_to_string(&config)?)
        .with_context(|| format!("read Cargo config {}", config.display()))?;
    for (key, spec) in entries.env {
        let (value, force) = match spec {
            Setting::Plain(value) => (value.into(), false),
            Setting::Detailed {
                value,
                force,
                relative,
            } => {
                let value = if relative {
                    normalize_path(&root.join(value)).into_os_string()
                } else {
                    value.into()
                };
                (value, force)
            }
        };
        if force {
            env.insert(key.into(), value);
        } else {
            env.entry(key.into()).or_insert(value);
        }
    }
    Ok(())
}

fn ensure_target_tmpdir(root: &Path, env: &Env) -> Result<()> {
    let build_dir = ["CARGO_BUILD_BUILD_DIR", "CARGO_TARGET_DIR"]
        .iter()
        .filter_map(|&key| env.get(std::ffi::OsStr::new(key)))
        .find(|value| !value.is_empty());
    let build_dir = build_dir.map_or_else(|| Path::new("target"), Path::new);
    fs::create_dir_all(root.join(build_dir).join("tmp"))?;
    Ok(())
}

fn cargo_on_path() -> OsString {
    env::var_os("PATH")
        .and_then(|path| {
            env::split_paths(&path)
                .map(|dir| dir.join(format!("cargo{}", env::consts::EXE_SUFFIX)))
                .find(|path| {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        path.metadata()
                            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                    }
                    #[cfg(not(unix))]
                    path.is_file()
                })
        })
        .map_or_else(|| "cargo".into(), PathBuf::into_os_string)
}

fn harness_env(harness: &Harness, bins: &Binaries, base: &Env) -> Env {
    let mut env = base.clone();
    env.entry("CARGO".into()).or_insert_with(cargo_on_path);
    env.insert("CARGO_MANIFEST_DIR".into(), harness.manifest_dir().into());
    env.insert(
        "CARGO_MANIFEST_PATH".into(),
        harness.artifact.manifest_path.as_os_str().to_owned(),
    );
    if let Some(bins) = bins.get(&harness.artifact.package_id) {
        for (name, path) in bins {
            env.insert(
                format!("CARGO_BIN_EXE_{name}").into(),
                path.as_os_str().to_owned(),
            );
        }
    }
    env
}

fn capture(mut command: Command, log: &File) -> Result<ExitStatus> {
    let status = command
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .status()?;
    Ok(status)
}

fn run_harness(
    harness: &Harness,
    bins: &Binaries,
    base: &Env,
    log: &Path,
    args: &[&str],
) -> Result<bool> {
    let mut log = File::create(log)?;
    let exe = &harness.executable;
    writeln!(log, "     Running {} ({})", harness.label(), exe.display())?;
    let mut command = select::child(exe);
    command
        .args(args)
        .current_dir(harness.manifest_dir())
        .envs(harness_env(harness, bins, base));
    let status = capture(command, &log).with_context(|| format!("run {}", exe.display()))?;
    if !status.success() {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = status.signal() {
                writeln!(
                    log,
                    "error: process didn't exit successfully: `{}` (signal: {signal})",
                    exe.display()
                )?;
                return Ok(false);
            }
        }
        writeln!(
            log,
            "error: test failed, to rerun pass `{}`",
            harness.selector().join(" ")
        )?;
    }
    Ok(status.success())
}

fn print_log(path: &Path, out: &mut impl Write) -> Result<()> {
    io::copy(&mut File::open(path)?, out)?;
    out.flush()?;
    Ok(())
}

fn run_harnesses(
    discovery: &Discovery,
    base: &Env,
    dir: &Path,
    args: &[&str],
    out: &mut impl Write,
) -> Result<bool> {
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        let (send, recv) = mpsc::channel();
        for _ in 0..4.min(discovery.harnesses.len()) {
            let send = send.clone();
            let next = &next;
            scope.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(harness) = discovery.harnesses.get(i) else {
                        break;
                    };
                    let log = dir.join(i.to_string());
                    let result = run_harness(harness, &discovery.package_bins, base, &log, args);
                    if send.send((log, result)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(send);
        collect_results(recv, discovery.harnesses.len(), out)
    })
}

fn collect_results(
    results: impl IntoIterator<Item = (PathBuf, Result<bool>)>,
    expected: usize,
    out: &mut impl Write,
) -> Result<bool> {
    let mut passed = true;
    let mut seen = BTreeSet::new();
    for (log, result) in results {
        if log.is_file() {
            print_log(&log, out)?;
        }
        passed &= result?;
        seen.insert(log);
    }
    anyhow::ensure!(seen.len() == expected, "missing workspace harness result");
    Ok(passed)
}

fn checked_stdout(command: &mut Command) -> Result<String> {
    let output = command.stderr(Stdio::inherit()).output()?;
    if !output.status.success() {
        bail!("{command:?}: {}", output.status);
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn verify_test_list(discovery: &Discovery, root: &Path, out: &mut impl Write) -> Result<()> {
    let Some(sample) = &discovery.sample else {
        return Ok(());
    };
    let args = ["--list", "--format", "terse"];
    let warm = checked_stdout(select::child(&sample.executable).args(args))?;
    let temp = tempfile::tempdir()?;
    let mut cargo = select::child("cargo");
    cargo
        .current_dir(root)
        .env("CARGO_TARGET_DIR", temp.path().join("target"))
        .env("CARGO_BUILD_BUILD_DIR", temp.path().join("intermediates"))
        .args(["test", "--locked", "-p", &sample.artifact.package_id])
        .args(sample.selector())
        .arg("--no-default-features");
    if !sample.artifact.features.is_empty() {
        cargo.args(["--features", &sample.artifact.features.join(",")]);
    }
    let cold = checked_stdout(cargo.arg("--").args(args))?;
    compare_lists(&sample.artifact.target.name, &warm, &cold, out)
}

fn compare_lists(name: &str, warm: &str, cold: &str, out: &mut impl Write) -> Result<()> {
    let mut actual: Vec<_> = warm.lines().collect();
    let mut expected: Vec<_> = cold.lines().collect();
    actual.sort_unstable();
    expected.sort_unstable();
    if actual != expected {
        eprint!("{}", test_list_diff(&actual, &expected));
        bail!("{name}: reused and cold test lists differ");
    }
    writeln!(
        out,
        "{name}: verified {} test and benchmark names against a cold build",
        actual.len()
    )?;
    out.flush()?;
    Ok(())
}

fn test_list_diff(actual: &[&str], expected: &[&str]) -> String {
    // Both lists are sorted. Merge them to find additions, removals and common context.
    use std::{cmp::Ordering::*, fmt::Write as _};
    let (mut a, mut b) = (0, 0);
    let mut diff = Vec::new();
    let mut changes = Vec::new();
    while a < actual.len() || b < expected.len() {
        let (prefix, line) = match (actual.get(a), expected.get(b)) {
            (Some(x), Some(y)) if x.cmp(y) == Equal => (' ', *x),
            (Some(x), Some(y)) if x.cmp(y) == Less => ('-', *x),
            (Some(x), None) => ('-', *x),
            (_, Some(y)) => ('+', *y),
            (None, None) => unreachable!(),
        };
        if prefix != ' ' {
            changes.push(diff.len());
        }
        diff.push((a, b, prefix, line));
        a += usize::from(prefix != '+');
        b += usize::from(prefix != '-');
    }
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for i in changes {
        let start = i.saturating_sub(3);
        let end = (i + 4).min(diff.len());
        match hunks.last_mut() {
            Some((_, last)) if *last >= start => *last = end,
            _ => hunks.push((start, end)),
        }
    }
    let format_range = |start, count| match count {
        0 => format!("{start},0"),
        1 => format!("{}", start + 1),
        _ => format!("{},{count}", start + 1),
    };
    let mut result = String::from("--- reused\n+++ cold\n");
    for (start, end) in hunks {
        let rows = &diff[start..end];
        let old = format_range(rows[0].0, rows.iter().filter(|row| row.2 != '+').count());
        let new = format_range(rows[0].1, rows.iter().filter(|row| row.2 != '-').count());
        let _ = writeln!(result, "@@ -{old} +{new} @@");
        for run in rows.chunk_by(|a, b| (a.2 == ' ') == (b.2 == ' ')) {
            for prefix in [' ', '-', '+'] {
                for &(_, _, _, line) in run.iter().filter(|row| row.2 == prefix) {
                    let _ = writeln!(result, "{prefix}{line}");
                }
            }
        }
    }
    result
}

/// Keep only the harnesses an iteration build chose from its changed paths
/// (hgl-ai#1698). Without the list, or when the choice cannot be made, every harness runs.
fn narrow(discovery: &mut Discovery, root: &Path, out: &mut impl Write) -> Result<()> {
    let value = env::var(select::CHANGED_ENV).ok();
    let Some(changed) = select::changed_from(value.as_deref()) else {
        return Ok(());
    };
    let value = env::var(select::CHANGED_ALL_ENV).ok();
    let Some(every) = select::changed_from(value.as_deref()) else {
        writeln!(
            out,
            "test selection: full suite: no {}",
            select::CHANGED_ALL_ENV
        )?;
        return Ok(());
    };
    let all = discovery.harnesses.len();
    let members = match select::load(root) {
        Ok(members) => members,
        Err(error) => {
            writeln!(out, "test selection: full suite: {error:#}")?;
            return Ok(());
        }
    };
    let choice = select::choose(&members, &changed, &every);
    if let select::Choice::Some { chosen, .. } = &choice {
        let ids: BTreeSet<_> = chosen.iter().map(|&i| members[i].id.as_str()).collect();
        discovery
            .harnesses
            .retain(|h| ids.contains(h.artifact.package_id.as_str()));
    }
    let kept = discovery.harnesses.len();
    writeln!(
        out,
        "{}",
        select::describe(&members, &choice, Some((kept, all)))
    )?;
    out.flush()?;
    Ok(())
}

pub(crate) fn run(options: &Options) -> Result<u8> {
    let root = env::current_dir()?;
    let mut out = io::stdout().lock();
    if options.plan {
        let value = env::var(select::CHANGED_ENV).ok();
        let Some(changed) = select::changed_from(value.as_deref()) else {
            bail!("--plan needs {}", select::CHANGED_ENV);
        };
        // By hand, the complete list defaults to the filtered one.
        let value = env::var(select::CHANGED_ALL_ENV).ok();
        let every = select::changed_from(value.as_deref()).unwrap_or_else(|| changed.clone());
        let members = select::load(&root)?;
        let choice = select::choose(&members, &changed, &every);
        writeln!(out, "{}", select::describe(&members, &choice, None))?;
        return Ok(0);
    }
    let Some(mut discovery) = discover(&root, options.message_format.is_some(), &mut out)? else {
        return Ok(1);
    };
    if options.verify_test_list {
        verify_test_list(&discovery, &root, &mut out)?;
    }
    narrow(&mut discovery, &root, &mut out)?;
    Ok(u8::from(!execute(&root, &discovery, &[], &mut out)?))
}

fn execute(
    root: &Path,
    discovery: &Discovery,
    args: &[&str],
    out: &mut impl Write,
) -> Result<bool> {
    let mut base: Env = env::vars_os().collect();
    // The tests run as in the full suite, whatever chose them.
    base.remove(std::ffi::OsStr::new(select::CHANGED_ENV));
    base.remove(std::ffi::OsStr::new(select::CHANGED_ALL_ENV));
    ensure_target_tmpdir(root, &base)?;
    base.entry("RUST_TEST_THREADS".into()).or_insert_with(|| {
        thread::available_parallelism()
            .map_or(1, |n| n.get().min(8))
            .to_string()
            .into()
    });
    apply_cargo_env(&mut base, root)?;
    let dir = tempfile::tempdir()?;
    let mut passed = run_harnesses(discovery, &base, dir.path(), args, out)?;
    if discovery.doctests {
        let path = dir.path().join("doc");
        let mut cargo = cargo_tests();
        cargo.arg("--doc").current_dir(root).envs(base);
        if !args.is_empty() {
            cargo.arg("--").args(args);
        }
        passed &= capture(cargo, &File::create(&path)?)?.success();
        print_log(&path, out)?;
    }
    Ok(passed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_pass_cannot_hide_a_failed_or_missing_harness() {
        let results = |first| [("one".into(), Ok(first)), ("two".into(), Ok(true))];
        assert!(collect_results(results(true), 2, &mut io::sink()).unwrap());
        assert!(!collect_results(results(false), 2, &mut io::sink()).unwrap());
        assert!(collect_results(results(true), 3, &mut io::sink()).is_err());
    }

    #[test]
    fn a_reused_harness_must_include_every_cold_test() {
        let cold = "one: test\ntwo: test\n";
        assert!(compare_lists("demo", "two: test\none: test", cold, &mut io::sink()).is_ok());
        assert!(compare_lists("demo", "one: test", cold, &mut io::sink()).is_err());
    }

    #[test]
    fn applies_config_fallback_override_and_relative_settings() {
        let repo = tempfile::tempdir().unwrap();
        let config = repo.path().join(".cargo");
        fs::create_dir(&config).unwrap();
        fs::write(
            config.join("config"),
            r#"
[env]
PLAIN = "config"
FORCED = {value = "configured", force = true}
RELATIVE = {value = "./a/../data", relative = true}
"#,
        )
        .unwrap();
        let mut env = Env::from([
            ("PLAIN".into(), "caller".into()),
            ("FORCED".into(), "caller".into()),
        ]);
        apply_cargo_env(&mut env, repo.path()).unwrap();
        assert_eq!(env[std::ffi::OsStr::new("PLAIN")], "caller");
        assert_eq!(env[std::ffi::OsStr::new("FORCED")], "configured");
        assert_eq!(
            env[std::ffi::OsStr::new("RELATIVE")],
            repo.path().join("data").as_os_str()
        );
    }

    #[test]
    fn creates_tmp_in_intermediates_before_target_dir() {
        let repo = tempfile::tempdir().unwrap();
        let env = Env::from([
            ("CARGO_BUILD_BUILD_DIR".into(), "build".into()),
            ("CARGO_TARGET_DIR".into(), "target".into()),
        ]);
        ensure_target_tmpdir(repo.path(), &env).unwrap();
        assert!(repo.path().join("build/tmp").is_dir());
        assert!(!repo.path().join("target").exists());
    }
}
