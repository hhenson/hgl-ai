//! `ci/v3-gate.sh --pack` (hgl-ai#3712): the release tests of units, run as v3's tester
//! runs them, by each unit's `tests.toml` in the pack of its recipe's `compile` step.
//!
//! No checkout is there: a copy of the sources is built, and that copy and every build
//! directory are moved away before the first test starts. So a test that reads
//! `../../contracts`, its package's directory or the build's program fails here too.
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    os::unix::{fs::symlink, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, mpsc},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use hgl_ai_checks::recipe::{Arch, Need, ParserKind, Platform, Recipe, Run, Step};
use serde_json::Value;

/// The sources and the build directories, in one directory that one rename takes away.
struct Live {
    dir: PathBuf,
    away: PathBuf,
}
impl Live {
    fn new(root: &Path) -> Result<Self> {
        let live = Self {
            dir: root.join("live"),
            away: root.join("away"),
        };
        // A run that was killed left it away.
        if live.away.exists() {
            fs::rename(&live.away, &live.dir)?;
        }
        fs::create_dir_all(&live.dir)?;
        Ok(live)
    }
    fn hide(&self) -> Result<()> {
        fs::rename(&self.dir, &self.away).context("cannot move the sources away")
    }
}
impl Drop for Live {
    // It comes back for what the next run need not compile again.
    fn drop(&mut self) {
        if self.away.exists() {
            let _ = fs::rename(&self.away, &self.dir);
        }
    }
}

/// `DIR FAILURES AT_ONCE UNIT...`, from the repository's root: work in DIR, write a line for
/// each failure to FAILURES and what a unit's failed steps wrote to FAILURES.UNIT, and test
/// AT_ONCE units side by side.
pub fn main(mut args: impl Iterator<Item = String>) -> Result<()> {
    let mut next = || args.next().context("expected DIR FAILURES AT_ONCE UNIT...");
    let root = PathBuf::from(next()?);
    let listed = next()?;
    let mut failures = File::create(&listed)?;
    let at_once: usize = next()?.parse()?;
    let units: Vec<String> = args.collect();
    fs::create_dir_all(&root)?;
    let root = fs::canonicalize(root)?;
    // A second run would take the sources away from this one. It ends with the process.
    let lock = File::create(root.join("lock"))?;
    lock.try_lock()
        .with_context(|| format!("another run works in {}", root.display()))?;
    let live = Live::new(&root)?;
    let sources = copy_sources(&live.dir.join("src"))?;
    let packs = root.join("packs");
    remove(&packs)?;

    let host = super::host()?;
    let mut packed = Vec::new();
    for unit in units {
        println!("v3-gate: units/{unit}: pack");
        match pack(&live.dir, &sources, &packs.join(&unit), &unit, host) {
            Ok(()) => packed.push(unit),
            Err(e) => writeln!(failures, "units/{unit}: pack: {e:#}")?,
        }
    }
    live.hide()?;
    let queue = Mutex::new(packed.into_iter());
    let failures = Mutex::new(failures);
    thread::scope(|scope| {
        let lanes: Vec<_> = (0..at_once)
            .map(|_| {
                scope.spawn(|| -> Result<()> {
                    loop {
                        let Some(unit) = queue.lock().unwrap().next() else {
                            return Ok(());
                        };
                        let Tested { said, red, failed } = test(&packs.join(&unit), &unit, host);
                        fs::write(format!("{listed}.{unit}"), red)?;
                        let mut failures = failures.lock().unwrap();
                        print!("{said}");
                        for line in failed {
                            writeln!(failures, "units/{unit}: {line}")?;
                        }
                    }
                })
            })
            .collect();
        lanes
            .into_iter()
            .try_for_each(|lane| lane.join().expect("a lane panicked"))
    })
}

fn remove(dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("cannot remove {}", dir.display()))?;
    }
    Ok(())
}

/// Every tracked file, as a builder's checkout has it, but as it is now and with its time:
/// Cargo compiles again only what changed. Answers their paths.
fn copy_sources(to: &Path) -> Result<Vec<String>> {
    remove(to)?;
    let listed = Command::new("git")
        .args(["ls-files", "-z"])
        .stderr(Stdio::inherit())
        .output()?;
    ensure!(listed.status.success(), "cannot list the tracked files");
    let mut copied = Vec::new();
    for path in String::from_utf8(listed.stdout)?.split_terminator('\0') {
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue; // Deleted, and not committed yet.
        };
        let dest = to.join(path);
        fs::create_dir_all(dest.parent().unwrap())?;
        if meta.is_symlink() {
            symlink(fs::read_link(path)?, &dest)?;
        } else {
            fs::copy(path, &dest)?;
            File::options()
                .write(true)
                .open(&dest)
                .and_then(|f| f.set_modified(meta.modified()?))
                .with_context(|| format!("cannot set the time of {path}"))?;
        }
        copied.push(path.to_owned());
    }
    Ok(copied)
}

/// Build the unit by its recipe's `compile` step and lay out what the builder packs
/// (`units/builder/src/pack.rs`): the programs that Cargo names, the declared artifacts
/// and the tracked test files.
fn pack(
    live: &Path,
    sources: &[String],
    pack: &Path,
    unit: &str,
    (platform, arch): (Platform, Arch),
) -> Result<()> {
    let dir = live.join("src/units").join(unit);
    let recipe = Recipe::parse(&fs::read_to_string(dir.join("recipe.toml"))?)?;
    let mut steps = recipe.steps.iter();
    let step = steps
        .find(|s| s.name == "compile")
        .context("recipe.toml has no step compile")?;
    let script = super::run_for(step, platform, arch).context("compile does not run here")?;
    missing_tool(step)?;
    let out = live.join("out").join(unit);
    remove(&out)?;
    fs::create_dir_all(&out)?;
    let text = |path: PathBuf| path.display().to_string();
    let own = BTreeMap::from([
        ("HGL_AI_BUILD_DIR".to_owned(), text(out.clone())),
        (
            "CARGO_TARGET_DIR".to_owned(),
            text(live.join("target").join(unit)),
        ),
        ("CARGO_BUILD_BUILD_DIR".to_owned(), text(live.join("build"))),
    ]);
    let messages = live.join("messages");
    let status = super::command(&dir, &recipe, step, script, &own)?
        .stdout(File::create(&messages)?)
        .status()?;
    ensure!(status.success(), "compile: {status}");

    let mut programs = BTreeMap::new();
    for line in BufReader::new(File::open(&messages)?).split(b'\n') {
        // A tool that the step runs may print any bytes between Cargo's messages.
        let Ok(v) = serde_json::from_slice::<Value>(&line?) else {
            continue;
        };
        let (Some(exe), "compiler-artifact") = (
            v["executable"].as_str(),
            v["reason"].as_str().unwrap_or_default(),
        ) else {
            continue;
        };
        let name = v["target"]["name"].as_str().context("unnamed target")?;
        let (to, kind) = match v["profile"]["test"].as_bool() {
            Some(true) => ("tests", v["target"]["kind"][0].as_str().unwrap_or_default()),
            _ => ("bin", ""),
        };
        let key = (to, name.to_owned(), kind.to_owned());
        let first = programs.insert(key, exe.to_owned());
        ensure!(
            first.is_none_or(|first| first == exe),
            "{to}/{name}: two programs"
        );
    }
    ensure!(!programs.is_empty(), "compile named no program");
    // As the builder: a test has its name before the library has it, and then a binary.
    for ((to, name, kind), exe) in programs.into_iter().rev() {
        let mut dest = pack.join(to).join(&name);
        if dest.exists() {
            dest.set_file_name(format!("{name}.{kind}"));
        }
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::copy(&exe, dest).with_context(|| format!("cannot copy {exe}"))?;
    }
    for artifact in &step.artifacts {
        let path = artifact.replace("$HGL_AI_BUILD_DIR", &text(out.clone()));
        let path = Path::new(&path);
        let to = pack.join("artifacts/compile");
        fs::create_dir_all(&to)?;
        let name = path.file_name().context("an artifact without a name")?;
        fs::copy(dir.join(path), to.join(name)).with_context(|| format!("no {artifact}"))?;
    }
    let prefix = format!("units/{unit}/");
    for file in sources.iter().filter_map(|path| path.strip_prefix(&prefix)) {
        let (first, rest) = file.split_once('/').unwrap_or((file, ""));
        let dest = match first {
            "tests" => {
                // Beside a program of the directory's name, its sources go elsewhere.
                let suite = rest.split_once('/').map(|(suite, _)| suite);
                let taken = suite.is_some_and(|suite| pack.join("tests").join(suite).is_file());
                pack.join(if taken { "test-sources" } else { "tests" })
                    .join(rest)
            }
            "scripts" | "rehearsal" | "rehearsal.toml" | "tests.toml" => pack.join(file),
            _ => continue,
        };
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::copy(dir.join(file), dest).with_context(|| format!("cannot copy {file}"))?;
    }
    Ok(())
}

fn missing_tool(step: &Step) -> Result<()> {
    for need in step.needs() {
        match need {
            Need::Step(_) => {}
            Need::Tool(name) => ensure!(super::has_tool(&name), "missing tool {name}"),
            other => bail!("unsupported prerequisite {other}"),
        }
    }
    Ok(())
}

#[derive(Default)]
struct Tested {
    /// What the steps said.
    said: String,
    /// What the failed ones wrote.
    red: String,
    /// Each failure.
    failed: Vec<String>,
}

/// Run every step of the pack's `tests.toml` that is for this host.
fn test(pack: &Path, unit: &str, host: (Platform, Arch)) -> Tested {
    let mut tested = Tested::default();
    if let Err(e) = steps(pack, unit, host, &mut tested) {
        tested.failed.push(format!("tests.toml: {e:#}"));
    }
    tested
}

fn steps(
    pack: &Path,
    unit: &str,
    (platform, arch): (Platform, Arch),
    Tested { said, red, failed }: &mut Tested,
) -> Result<()> {
    let recipe = Recipe::parse_tests(&fs::read_to_string(pack.join("tests.toml"))?)?;
    ensure!(recipe.unit.as_deref() == Some(unit), "wrong unit");
    let mut passed = BTreeSet::new();
    let mut run = 0;
    for step in &recipe.steps {
        // Not by its triggers: a step of the nightly alone is packed too.
        let here = step
            .platforms
            .as_ref()
            .is_none_or(|p| p.contains(&platform))
            && step.arch.as_ref().is_none_or(|a| a.contains(&arch));
        let script = match &step.run {
            Run::One(s) => Some(s),
            Run::PerPlatform(m) => m.get(env::consts::OS).or_else(|| m.get("default")),
        };
        let (true, Some(script)) = (here, script) else {
            continue;
        };
        run += 1;
        let name = &step.name;
        // Said at once: what a step wrote comes with its unit's end, which a stop prevents.
        println!("v3-gate: units/{unit}: tests.toml: {name} starts");
        *said += &format!("v3-gate: units/{unit}: tests.toml: {name}: {script}\n");
        let waits = step.needs().into_iter().find_map(|need| match need {
            Need::Step(other) if !passed.contains(&other) => Some(other),
            _ => None,
        });
        if let Some(other) = waits {
            failed.push(format!("tests.toml: {name}: not run, {other} did not pass"));
            continue;
        }
        let output = missing_tool(step).and_then(|()| run_step(pack, &recipe, step, script));
        let (output, ending) = match output {
            Ok(ended) => ended,
            Err(e) => (String::new(), Some(format!("{e:#}"))),
        };
        *said += &output;
        let Some(why) = ending else {
            passed.insert(name.clone());
            continue;
        };
        failed.push(format!("tests.toml: {name}: {why}"));
        *red += &output;
        let tests = output.lines().filter_map(|line| {
            let test = line.strip_prefix("test ")?.strip_suffix(" ... FAILED")?;
            Some(format!("test {test}"))
        });
        failed.extend(tests.collect::<BTreeSet<_>>());
    }
    ensure!(run > 0, "no step runs here");
    Ok(())
}

/// What the step wrote, and why it did not pass.
fn run_step(
    pack: &Path,
    recipe: &Recipe,
    step: &Step,
    script: &str,
) -> Result<(String, Option<String>)> {
    let out = pack.join("run").join(&step.name);
    fs::create_dir_all(&out)?;
    // Below the caller's TMPDIR and short: a socket's path has room for about 100 bytes.
    let tmp = tempfile::Builder::new()
        .prefix("p")
        .rand_bytes(4)
        .tempdir()?;
    let own = BTreeMap::from([
        ("HGL_AI_BUILD_DIR".to_owned(), out.display().to_string()),
        ("TMPDIR".to_owned(), tmp.path().display().to_string()),
    ]);
    let log = pack.join("run").join(format!("{}.log", step.name));
    let to = File::create(&log)?;
    let mut command = super::command(pack, recipe, step, script, &own)?;
    // The tester has no Cargo directories to give.
    for key in ["CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR", "HGL_AI_SRC"] {
        command.env_remove(key);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(to.try_clone()?)
        .stderr(to)
        .process_group(0)
        .spawn()?;
    let group = format!("-{}", child.id());
    let (ended, end) = mpsc::channel();
    let waiter = thread::spawn(move || ended.send(child.wait()));
    let limit = step.time.as_deref().and_then(seconds);
    let status = match limit {
        Some(limit) => end.recv_timeout(Duration::from_secs(limit)).ok(),
        None => end.recv().ok(),
    };
    // What a test left running ends with its step, as in the tester's cap.
    let _ = Command::new("kill")
        .args(["-KILL", "--", &group])
        .stderr(Stdio::null())
        .status();
    let _ = waiter.join();
    let output = String::from_utf8_lossy(&fs::read(&log)?).into_owned();
    let why = match status.transpose()? {
        None => Some(format!(
            "stopped after its time, {}",
            step.time.as_deref().unwrap_or_default()
        )),
        Some(status) if !status.success() => Some(status.to_string()),
        Some(_) if step.parser == ParserKind::Cargo && !passed_a_test(&output) => {
            Some("ran no test".to_owned())
        }
        Some(_) => None,
    };
    Ok((output, why))
}

fn passed_a_test(output: &str) -> bool {
    let mut results = output.lines().filter_map(|line| {
        let counts = line.strip_prefix("test result: ok. ")?;
        counts.split_once(" passed")?.0.parse::<u64>().ok()
    });
    results.any(|passed| passed > 0)
}

/// A step's `time`, whose form `Recipe::validate` has checked.
fn seconds(time: &str) -> Option<u64> {
    let time = time.trim();
    let (number, unit) = time.split_at(
        time.find(|c: char| !c.is_ascii_digit())
            .unwrap_or(time.len()),
    );
    let unit = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return None,
    };
    number.parse::<u64>().ok()?.checked_mul(unit)
}
