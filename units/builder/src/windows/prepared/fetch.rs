//! One fresh checkout per request. Git and each PowerShell step run under
//! the same cancellation and job cleanup rules as prepared work.
use super::{BuilderRoot, Checkout, Directory, End, HubRun, Inspect, Limits, Outcome, execute};
use crate::{
    Need, Recipe, Step,
    build::{BuildStatus, Platform},
    pieces::stream,
    recipe::{ARTIFACT_FILES, ARTIFACT_LIMIT, DEFAULT_TIME, wildcard},
    revision::check_head,
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::windows::validate;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::windows::io::OwnedHandle,
    path::{Path, PathBuf},
    process::Command,
};

/// A trusted local repository or an HTTPS remote. Never take a URL from a request.
pub(super) fn source(value: &OsStr) -> Result<OsString> {
    if let Some(url) = value.to_str().and_then(|v| v.strip_prefix("https://")) {
        ensure!(
            !url.starts_with('/')
                && !url.contains(['@', '?', '#', '\\'])
                && url
                    .split_once('/')
                    .is_some_and(|(_, path)| !path.is_empty())
                && !url.chars().any(char::is_whitespace),
            "expected an HTTPS repository without credentials or query"
        );
        Ok(value.to_owned())
    } else {
        Ok(Directory::open(Path::new(value), false)?
            .path()
            .as_os_str()
            .to_owned())
    }
}

fn fresh(parent: &Directory, name: &str) -> Result<Directory> {
    validate(Path::new(name))?;
    let path = parent.path().join(name);
    fs::create_dir(&path)?;
    Ok(Directory::open(&path, false)?)
}

fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = File::create_new(path)?;
    file.write_all(bytes)?;
    Ok(file.sync_all()?)
}

struct Build<'a> {
    id: &'a str,
    head: &'a str,
    src: Directory,
    output: Directory,
    /// Where a step's artifacts are copied, outside what is published.
    collected: Directory,
    artifacts: Directory,
    log: File,
    verified: bool,
    step: Option<String>,
    files: Vec<String>,
    steps: Vec<Value>,
    ranges: Vec<std::ops::Range<u64>>,
    recipe: Value,
    version: Option<String>,
}

impl Build<'_> {
    fn worker(&self, action: &str) -> Result<Command> {
        let mut command = Command::new(std::env::current_exe()?);
        // Recipe tools must see the same checkout as the fetch worker.
        crate::revision::clear_git_env(&mut command);
        command
            .arg(action)
            .arg(self.src.path())
            .stdout(self.log.try_clone()?)
            .stderr(self.log.try_clone()?);
        Ok(command)
    }

    fn run(
        &mut self,
        checkout: &mut Checkout,
        remote: &OsStr,
        stop: &OwnedHandle,
        expected: Option<HubRun<'_>>,
        width: &mut super::hub::LiveStepWidth,
    ) -> Result<Outcome> {
        let mut fetch = self.worker("__fetch-revision")?;
        fetch.arg(remote).arg(self.head);
        if let Some(run) = expected {
            fetch
                .arg(run.unit)
                .arg(self.output.path().join("unit-version"));
        }
        let drain = expected.map(|run| run.drain);
        let limits = Limits {
            bytes: crate::recipe::DEFAULT_MEMCAP_GB << 30,
            time: crate::config::parse_duration(DEFAULT_TIME).expect("valid"),
        };
        let (end, result) = execute(&mut fetch, limits, checkout, stop, drain, || Ok(()))?;
        if result.status == BuildStatus::Stopped {
            return Ok(result);
        }
        ensure!(
            end != End::Deadline,
            "the fetch reached its {DEFAULT_TIME} time limit"
        );
        ensure!(
            result.status == BuildStatus::Pass,
            "revision unavailable or checkout did not match"
        );
        // Detached HEAD is a plain file. Keep its directory and contents
        // pinned across steps, just as we pin the recipe below.
        let git = Directory::open(&self.src.path().join(".git"), false)?;
        let mut head_file = git.read("HEAD")?;
        let mut actual = String::new();
        head_file.read_to_string(&mut actual)?;
        ensure!(
            actual.trim() == self.head,
            "checkout is not detached at requested commit"
        );
        self.verified = true;
        writeln!(self.log, "verified {}", self.head)?;
        // Pin this exact recipe against replacement and writes throughout
        // the run. Each step worker reads it again to plan its command.
        let mut recipe_file = self.src.read("recipe.toml")?;
        let mut text = String::new();
        recipe_file.read_to_string(&mut text)?;
        let recipe = Recipe::parse(&text).map_err(crate::RecipeError::told)?;
        let rev = crate::digest(text.as_bytes());
        self.recipe = json!({"repo":recipe.repo, "unit":recipe.unit,
            "rev":rev});
        if let Some(run) = expected {
            ensure!(
                recipe.repo == run.repo && recipe.unit.as_deref() == Some(run.unit),
                "recipe belongs to another unit"
            );
            let mut version = String::new();
            self.output
                .read("unit-version")?
                .read_to_string(&mut version)?;
            fs::remove_file(self.output.path().join("unit-version"))?;
            check_head(&version)?;
            self.version = Some(version);
        }
        let steps = recipe.plan(Platform::Windows, None)?;
        let mut ran = false;
        for step in steps.into_iter().filter(|s| s.on_arch(Some("x86_64"))) {
            self.step = Some(step.name.clone());
            let begin = self.log.stream_position()?;
            writeln!(self.log, "step {}", step.name)?;
            for need in &step.needs {
                ensure!(
                    matches!(Need::parse(need)?, Need::Step(_) | Need::Tool(_)),
                    "unstaged dependency {need}"
                );
            }
            let mut worker = self.worker("__prepared-step")?;
            worker
                .arg(&step.name)
                .arg(width.reread().to_string())
                .env("HGL_AI_BUILD_ID", self.id)
                .env("HGL_AI_SRC", self.src.path())
                .env("HGL_AI_BUILD_DIR", self.output.path())
                .env("CARGO_TARGET_DIR", self.output.path().join("target"))
                .env(
                    "CARGO_BUILD_BUILD_DIR",
                    self.output.path().join("intermediates"),
                );
            let limits = Limits::of(step);
            let (end, mut result) = execute(&mut worker, limits, checkout, stop, drain, || Ok(()))?;
            if result.status == BuildStatus::Stopped {
                return Ok(result);
            }
            let reason = (end == End::Deadline).then(|| {
                let time = step.time.as_deref().unwrap_or(DEFAULT_TIME);
                format!("reached its {time} time limit")
            });
            if let Some(reason) = &reason {
                // The killed step can leave a line without its end.
                writeln!(self.log, "\nstep {} {reason}", step.name)?;
            }
            // No descendant can still write the outputs we collect.
            let first = self.files.len();
            if let Err(error) = self.collect(step) {
                writeln!(self.log, "artifact collection failed: {error}")?;
                if result.status == BuildStatus::Pass {
                    result = Outcome {
                        status: BuildStatus::Fail,
                        code: None,
                    };
                }
            }
            self.record_step(&step.name, begin, first, &result)?;
            if let Some(reason) = reason {
                self.steps.last_mut().expect("recorded")["reason"] = reason.into();
            }
            if result.status != BuildStatus::Pass {
                return Ok(result);
            }
            ran = true;
        }
        ensure!(ran, "no Windows x64 steps");
        self.step = None;
        Ok(Outcome {
            status: BuildStatus::Pass,
            code: Some(0),
        })
    }

    fn record_step(
        &mut self,
        name: &str,
        begin: u64,
        first: usize,
        result: &Outcome,
    ) -> Result<()> {
        self.ranges.push(begin..self.log.stream_position()?);
        let mut row = json!({"name":name, "status":result.status,
            "log":format!("step-{}.log", self.steps.len()), "artifacts": &self.files[first..]});
        if let Some(code) = result.code {
            row["exit"] = code.into();
        }
        self.steps.push(row);
        Ok(())
    }

    /// Publish and record a step's artifacts once all of them are copied, and else none.
    fn collect(&mut self, step: &Step) -> Result<()> {
        if step.artifacts.is_empty() {
            return Ok(());
        }
        let selected = self.select(step)?;
        // A refused copy stays in the workspace, as all else there does.
        let dest = fresh(&self.collected, &step.name)?;
        let files = copy_all(&dest, &step.name, selected)?;
        let from = dest.path().to_owned();
        drop(dest); // Its pins refuse the move.
        fs::rename(from, self.artifacts.path().join(&step.name))?;
        self.files.extend(files);
        Ok(())
    }

    /// Check every declared path and pin its files. Nothing is copied yet.
    fn select(&self, step: &Step) -> Result<Vec<Selected>> {
        let cwd = Path::new(&step.cwd);
        validate(cwd)?;
        ensure!(cwd.is_relative(), "invalid artifact working directory");
        let mut selected = Vec::new();
        let mut seen = BTreeSet::new();
        let mut left = ARTIFACT_LIMIT;
        for spec in &step.artifacts {
            let spec = spec
                .replace('\\', "/")
                .replace("${HGL_AI_BUILD_DIR}/", "$HGL_AI_BUILD_DIR/")
                .replace("${HGL_AI_SRC}/", "$HGL_AI_SRC/");
            let (base, pattern) = if let Some(p) = spec.strip_prefix("$HGL_AI_BUILD_DIR/") {
                (self.output.path().to_owned(), p)
            } else if let Some(p) = spec.strip_prefix("$HGL_AI_SRC/") {
                (self.src.path().to_owned(), p)
            } else {
                (self.src.path().join(cwd), spec.as_str())
            };
            let path = Path::new(pattern);
            validate(path)?;
            ensure!(
                path.is_relative()
                    && !pattern.contains('$')
                    && !pattern.split('/').any(|p| p.eq_ignore_ascii_case(".git")),
                "invalid artifact path"
            );
            let leaf = path
                .file_name()
                .and_then(OsStr::to_str)
                .context("missing artifact name")?;
            let parent = path.parent().context("missing artifact parent")?;
            let dir = Directory::open(&base.join(parent), false)?;
            ensure!(
                dir.path().starts_with(self.output.path())
                    || dir
                        .path()
                        .strip_prefix(self.src.path())
                        .is_ok_and(|relative| !relative
                            .iter()
                            .any(|part| part.eq_ignore_ascii_case(".git"))),
                "artifact outside source or build directory"
            );
            let mut matched = false;
            for entry in fs::read_dir(dir.path())? {
                let entry = entry?;
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("invalid artifact name"))?;
                ensure!(
                    !name.contains(['\n', '\r']),
                    "artifact name has a line break"
                );
                if !wildcard(leaf, &name) {
                    continue;
                }
                matched = true;
                if !seen.insert(entry.path()) {
                    continue;
                }
                validate(Path::new(&name))?;
                ensure!(seen.len() <= ARTIFACT_FILES, "too many artifacts");
                let file = dir.read(&name)?;
                let size = file.metadata()?.len();
                ensure!(size <= left, "artifact size limit");
                // Pack paths are relative to the unit (or build output)
                // so tests/foo.exe still sits beside tests.toml on another host.
                let relative = if step.name == "pack" {
                    parent
                        .join(&name)
                        .components()
                        .filter_map(|part| match part {
                            std::path::Component::Normal(name) => Some(name.to_owned()),
                            _ => None, // validate() above rejects everything except a leading dot.
                        })
                        .collect::<PathBuf>()
                } else {
                    Path::new(&name).to_owned()
                };
                left -= size;
                selected.push(Selected {
                    file,
                    size,
                    relative,
                });
            }
            ensure!(matched, "no match for {spec}");
        }
        Ok(selected)
    }
}

/// An artifact that passed its checks, held open against writes.
struct Selected {
    file: File,
    size: u64,
    relative: PathBuf,
}

fn copy_all(dest: &Directory, step: &str, selected: Vec<Selected>) -> Result<Vec<String>> {
    let mut files = Vec::with_capacity(selected.len());
    for artifact in selected {
        let target = dest.path().join(&artifact.relative);
        let _pin = Directory::open(target.parent().unwrap(), true)?;
        copy_file(artifact.file, artifact.size, &target)?;
        let path = artifact
            .relative
            .iter()
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        ensure!(
            !path.contains(['\n', '\r']),
            "artifact name has a line break"
        );
        files.push(format!("artifacts/{step}/{path}"));
    }
    Ok(files)
}

fn copy_file(file: File, size: u64, path: &Path) -> Result<()> {
    let mut output = File::create_new(path)?;
    let copied = (|| -> Result<()> {
        ensure!(
            io::copy(&mut file.take(size), &mut output)? == size,
            "short artifact"
        );
        Ok(output.sync_all()?)
    })();
    drop(output);
    if copied.is_err() {
        fs::remove_file(path)?;
    }
    copied
}

/// Mask the build's log and each step's part of it in one pass, so a secret across two
/// steps is masked in both.
fn publish_logs(log: &mut File, steps: &[std::ops::Range<u64>], stage: &Directory) -> Result<()> {
    let len = log.metadata()?.len();
    log.rewind()?;
    let create = |name: &str| File::create_new(stage.path().join(name));
    let mut outputs = vec![(0..len, create("build.log")?)];
    for (i, range) in steps.iter().enumerate() {
        outputs.push((range.clone(), create(&format!("step-{i}.log"))?));
    }
    stream::mask_ranges(log.take(len), stream::WINDOW, &mut outputs)?;
    for (_, file) in outputs {
        file.sync_all()?;
    }
    Ok(())
}

pub(super) fn build(
    root: &BuilderRoot,
    id: &str,
    remote: &OsStr,
    head: &str,
    stop: &OwnedHandle,
    admit: impl FnOnce(&[u8]) -> Result<()>,
    expected: Option<HubRun<'_>>,
) -> Result<usize> {
    let mut width = expected.map_or_else(super::hub::LiveStepWidth::new, |run| {
        super::hub::LiveStepWidth::seeded(run.step_jobs)
    });
    width.reread();
    publish(root, id, head, admit, |build, checkout| {
        build.run(checkout, remote, stop, expected, &mut width)
    })?;
    Ok(width.jobs())
}

fn publish(
    root: &BuilderRoot,
    id: &str,
    head: &str,
    admit: impl FnOnce(&[u8]) -> Result<()>,
    run: impl FnOnce(&mut Build<'_>, &mut Checkout) -> Result<Outcome>,
) -> Result<()> {
    check_head(head)?;
    let jobs = Directory::open(&root.root.path().join("jobs"), true)?;
    let results = Directory::open(&root.root.path().join("results"), true)?;
    match fs::symlink_metadata(results.path().join(id)) {
        Ok(_) => bail!("result already exists"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let work = fresh(&jobs, id)?;
    let mut checkout = Checkout::try_open(work.path())?.context("checkout in use")?;
    let stage = fresh(&results, &format!(".{id}"))?;
    let raw = work.path().join("raw.log");
    let mut build = Build {
        id,
        head,
        src: fresh(&work, "src")?,
        output: fresh(&work, "build")?,
        collected: fresh(&work, "collected")?,
        artifacts: fresh(&stage, "artifacts")?,
        log: File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&raw)?,
        verified: false,
        step: None,
        files: Vec::new(),
        steps: Vec::new(),
        ranges: Vec::new(),
        recipe: Value::Null,
        version: None,
    };
    admit(format!("fetch {head}").as_bytes())?;
    let mut reason = None;
    let outcome = match run(&mut build, &mut checkout) {
        Ok(result) => result,
        Err(error) => {
            writeln!(build.log, "not run: {error}")?;
            reason = Some(crate::redact::redact(&error.to_string()));
            Outcome {
                status: BuildStatus::NotRun,
                code: None,
            }
        }
    };
    publish_logs(&mut build.log, &build.ranges, &stage)?;
    build.files.sort();
    if outcome.status == BuildStatus::Pass {
        let mut inventory = String::new();
        for path in &build.files {
            ensure!(
                !path.contains(['\n', '\r']),
                "artifact name has a line break"
            );
            inventory.push_str(path);
            inventory.push('\n');
        }
        save(
            &build.artifacts.path().join("@artifacts.txt"),
            inventory.as_bytes(),
        )?;
    }
    let result = json!({
        "id":id, "head":head, "verified":build.verified,"version":build.version, "status":outcome.status,
        "code":outcome.code, "step":build.step, "reason":reason,
        "log":"build.log", "artifacts":build.files, "steps":build.steps, "recipe":build.recipe
    });
    save(
        &stage.path().join("result.json"),
        &serde_json::to_vec(&result)?,
    )?;
    drop(build);
    fs::remove_file(raw)?;
    let from = stage.path().to_owned();
    drop(stage);
    // The owner still holds both locks. Readers see all three together.
    fs::rename(from, results.path().join(id))?;
    Ok(())
}

/// The directory rename is the single commit point. There is no second
/// outcome to reconcile after a crash between publication and lock release.
pub(super) fn published(root: &BuilderRoot, id: &str, head: &str, query: Inspect) -> Result<Value> {
    check_head(head)?;
    let path = root.root.path().join("results").join(id);
    let dir = match Directory::open(&path, false) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(json!({"id":id,"head":head,"status":BuildStatus::Stopped}));
        }
        Err(e) => return Err(e.into()),
    };
    let mut file = dir.read("result.json")?;
    let mut result = match query {
        Inspect::Hub => crate::pieces::read_hub_result(&mut file)?,
        Inspect::Status | Inspect::Wait | Inspect::Cancel => {
            crate::pieces::read_local_result(&mut file).context("invalid result manifest")?
        }
    };
    if result["id"] != id || result["head"] != head {
        bail!("published build identity mismatch");
    }
    result["result"] = json!(format!("results/{id}/result.json"));
    Ok(result)
}

#[test]
fn wait_and_restarted_status_keep_an_inventory_too_large_for_the_hub() -> Result<()> {
    use super::{hub, inspect};
    use crate::windows_hub::Backend;
    use std::sync::Arc;

    let dir = tempfile::tempdir()?;
    let id = "20261227-010203-abcdef";
    let head = "a".repeat(40);
    let root = BuilderRoot::open(dir.path())?;
    let claim = root.build(id)?;
    publish(
        &root,
        id,
        &head,
        |marker| Ok(claim.file().write_all(marker)?),
        |build, _| {
            // Supply the paths at the collection boundary. Use the real step
            // records and publication without launching 150 PowerShell jobs.
            build.verified = true;
            build.recipe = json!({"repo":"demo","unit":"sample","rev":1});
            build.version = Some(head.clone());
            let pass = Outcome {
                status: BuildStatus::Pass,
                code: Some(0),
            };
            for i in 0..150 {
                let name = format!("step{i:03}");
                let first = build.files.len();
                for n in 0..100 {
                    build.files.push(format!("artifacts/{name}/{n:0140}"));
                }
                build.record_step(&name, 0, first, &pass)?;
            }
            Ok(pass)
        },
    )?;
    drop(claim);
    let result = inspect(&root, id, Inspect::Wait)?;
    assert_eq!(result["status"], "pass");
    assert_eq!(result["artifacts"].as_array().unwrap().len(), 15000);
    assert_eq!(
        result["steps"][149]["artifacts"][99],
        result["artifacts"][14999]
    );
    assert!(
        fs::metadata(dir.path().join(result["result"].as_str().unwrap()))?.len()
            > crate::pieces::MAX_STATUS
    );
    drop(root);

    let root = Arc::new(BuilderRoot::open(dir.path())?);
    assert!(inspect(&root, id, Inspect::Status)? == result);
    assert_eq!(
        inspect(&root, id, Inspect::Hub).unwrap_err().to_string(),
        "result manifest exceeds the hub limit"
    );
    let backend = hub::Native::new("unused".into(), root, dir.path().as_os_str())?;
    let row = json!({"id":id,"head":head,"repo":"demo","unit":"sample",
        "recipe_rev":1,"version":head,"steps":result["steps"]});
    assert_eq!(
        backend.read(&row, "step-0.log").unwrap_err().to_string(),
        "result manifest exceeds the hub limit"
    );
    Ok(())
}

#[test]
fn a_large_log_is_published_and_a_rejected_collection_leaves_no_artifact() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let id = "20261227-010203-abcdef";
    let root = BuilderRoot::open(dir.path())?;
    let recipe = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "early"
run = "exit 0"
artifacts = ["one.txt"]
[[step]]
name = "missing"
run = "exit 0"
artifacts = ["one.txt", "absent.txt"]
[[step]]
name = "colliding"
run = "exit 0"
artifacts = ["one.txt", "$HGL_AI_BUILD_DIR/one.txt"]
"#,
    )?;
    publish(
        &root,
        id,
        &"a".repeat(40),
        |_| Ok(()),
        |build, _| {
            for tree in [&build.src, &build.output] {
                fs::write(tree.path().join("one.txt"), "one")?;
            }
            let line = format!("{}\n", "x".repeat(1023));
            for step in recipe.plan(Platform::Windows, None)? {
                let (begin, first) = (build.log.stream_position()?, build.files.len());
                assert_eq!(build.collect(step).is_ok(), step.name == "early");
                if step.name == "early" {
                    build.log.write_all(line.repeat(17 << 10).as_bytes())?;
                    writeln!(build.log, "-----BEGIN PRIVATE KEY-----\nSAMPLE_ONE")?;
                } else if step.name == "missing" {
                    writeln!(
                        build.log,
                        "SAMPLE_TWO\n-----END PRIVATE KEY-----\nlast line"
                    )?;
                }
                let pass = Outcome {
                    status: BuildStatus::Pass,
                    code: Some(0),
                };
                build.record_step(&step.name, begin, first, &pass)?;
            }
            Ok(Outcome {
                status: BuildStatus::Fail,
                code: None,
            })
        },
    )?;
    let result = root.root.path().join("results").join(id);
    let manifest: Value = serde_json::from_slice(&fs::read(result.join("result.json"))?)?;
    assert_eq!(manifest["artifacts"], json!(["artifacts/early/one.txt"]));
    assert_eq!(manifest["steps"][0]["artifacts"], manifest["artifacts"]);
    for step in [1, 2] {
        assert_eq!(manifest["steps"][step]["artifacts"], json!([]));
    }
    // The first of the colliding copies was made, but never in the published tree.
    let work = root.root.path().join("jobs").join(id);
    assert!(work.join("collected/colliding/one.txt").is_file());
    assert_eq!(fs::read_dir(result.join("artifacts"))?.count(), 1);
    let whole = fs::read_to_string(result.join("build.log"))?;
    let early = fs::read_to_string(result.join("step-0.log"))?;
    let next = fs::read_to_string(result.join("step-1.log"))?;
    assert!(early.len() > 17 << 20);
    assert!(early.ends_with("x\n[redacted]"));
    assert_eq!(next, "[redacted]\nlast line\n");
    assert!(whole.starts_with(&early) && whole.ends_with("[redacted]\nlast line\n"));
    Ok(())
}
