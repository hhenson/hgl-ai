//! A kept pack is immutable. Only a private copy goes into a writable
//! workspace. Concurrent readers share the transfer, never the workspace.
use super::*;
use crate::recipe::Need;
use tokio::sync::OnceCell;

#[derive(Debug, thiserror::Error)]
#[error("test pack unavailable")]
pub(crate) struct MissingPack;

struct Pack {
    dir: tempfile::TempDir,
    files: BTreeMap<PathBuf, [u8; 32]>,
}

type Slot = Arc<OnceCell<Arc<Pack>>>;
type Entries = BTreeMap<[u8; 32], (hgl_ai_kit::Time, Slot)>;
#[derive(Default)]
pub(super) struct Packs(Mutex<Entries>);

impl Lane {
    pub(crate) fn program_dir(&self) -> Result<tempfile::TempDir> {
        let root = self.cfg.root.join("programs");
        fs::create_dir_all(&root)?;
        ensure!(
            root.symlink_metadata()?.is_dir(),
            "invalid programs directory"
        );
        Ok(tempfile::tempdir_in(root)?)
    }

    pub(super) async fn program_pack(
        &self,
        pieces: Pieces<'_>,
        dest: &Path,
        inputs: &mut BTreeMap<PathBuf, [u8; 32]>,
        cancel: &Cancel,
        send: &tokio::sync::watch::Sender<Value>,
    ) -> Result<u64> {
        let b = pieces.build;
        let until = b["compile_only"]["keep"]["until"]
            .as_str()
            .and_then(hgl_ai_kit::clock::parse_stamp);
        let now = pieces.hub.clock().now();
        let identity = json!([
            b["id"],
            b["tree"],
            b["host"],
            b["reused"],
            b["steps"],
            b["compile_only"]
        ]);
        let key: [u8; 32] = Sha256::digest(serde_json::to_vec(&identity)?).into();
        let slot = if let Some(until) = until {
            ensure!(now < until, MissingPack);
            let mut packs = self.packs.0.lock().unwrap();
            packs.retain(|_, (end, _)| *end > now);
            packs
                .entry(key)
                .or_insert_with(|| (until, Slot::default()))
                .1
                .clone()
        } else {
            // Legacy builds have no lease on a local copy.
            Slot::default()
        };
        let pack = slot
            .get_or_try_init(|| async {
                let dir = self.program_dir()?;
                let mut files = BTreeMap::new();
                fetch(pieces, dir.path(), &mut files, cancel, send)
                    .await
                    .context(MissingPack)?;
                let pack = Pack { dir, files };
                #[cfg(unix)]
                let pack = {
                    let stop = cancel.clone();
                    tokio::task::spawn_blocking(move || expand(pack, &stop)).await??
                };
                Ok::<_, anyhow::Error>(Arc::new(pack))
            })
            .await?
            .clone();
        let dest = dest.to_owned();
        let cancel = cancel.clone();
        let mut left = u64::from(self.figures().build_artifacts_gib) << 30;
        let (copied, remaining) = tokio::task::spawn_blocking(move || {
            let mut copied = BTreeMap::new();
            for (file, digest) in &pack.files {
                ensure!(!cancel.is_cancelled(), "ended");
                let target = dest.join(file.strip_prefix(pack.dir.path())?);
                fs::create_dir_all(target.parent().unwrap())?;
                let size = fs::copy(file, &target)?;
                left = left
                    .checked_sub(size)
                    .context("pack exceeds artifact limit")?;
                let mut hash = Sha256::new();
                std::io::copy(&mut fs::File::open(&target)?, &mut hash)?;
                ensure!(
                    <[u8; 32]>::from(hash.finalize()) == *digest,
                    "changed test pack"
                );
                copied.insert(target, *digest);
            }
            Ok::<_, anyhow::Error>((copied, left))
        })
        .await??;
        inputs.extend(copied);
        Ok(remaining)
    }
}

/// Include the transitive prerequisites of a selected step. A dependency
/// unavailable on this host rules out that program alone.
fn include(recipe: &Recipe, name: &str, selected: &mut BTreeSet<String>) -> bool {
    if !selected.insert(name.to_owned()) {
        return true;
    }
    let Some(step) = recipe.steps.iter().find(|s| s.name == name) else {
        return false;
    };
    step.applies(crate::build::Platform::current().unwrap())
        && step.on_arch(Some(std::env::consts::ARCH))
        && step.needs().into_iter().all(|need| match need {
            Need::Step(dep) => include(recipe, &dep, selected),
            _ => true,
        })
}

pub(super) fn select(
    recipe: &mut Recipe,
    pack: &Path,
    names: &[String],
    ids: &mut BTreeMap<String, String>,
) -> Result<Vec<String>> {
    let mut selected = BTreeSet::new();
    let platform = crate::build::Platform::current().context("unknown tester platform")?;
    #[cfg(unix)]
    split_archives(recipe, platform)?;
    let mut runners = recipe.steps.iter().filter(|s| {
        s.applies(platform)
            && s.on_arch(Some(std::env::consts::ARCH))
            && s.env
                .get(driver::test_retry::MODE)
                .is_some_and(|v| v == "1")
    });
    let runner = runners.next().cloned().filter(|_| runners.next().is_none());
    for (i, name) in names.iter().enumerate() {
        let mut step = name.clone();
        if !recipe.steps.iter().any(|s| s.name == *name) {
            // Program names are contract identifiers, not necessarily
            // valid step/log names. Keep them out of filenames we create.
            step = format!("program-{i}");
            let mut suffix = 0;
            while names.contains(&step) || recipe.steps.iter().any(|s| s.name == step) {
                suffix += 1;
                step = format!("program-{i}-{suffix}");
            }
            let path = format!("tests/{name}");
            let literal = name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_:.-".contains(&b));
            let mut suite = if literal && pack.join(&path).is_file() {
                // Preserve a unique recipe entry's arguments and needs
                // even when the request names the binary itself.
                let mut matching = recipe.steps.iter().filter(|s| {
                    s.cwd == "."
                        && s.applies(platform)
                        && s.on_arch(Some(std::env::consts::ARCH))
                        && s.run_for(platform).is_some_and(|cmd| {
                            !cmd.contains("&&")
                                && cmd.trim_start_matches("./").split_whitespace().next()
                                    == Some(path.as_str())
                        })
                });
                match (matching.next(), matching.next()) {
                    (Some(declared), None) => declared.clone(),
                    (None, None) => serde_json::from_value(json!({"name":step,"run":path}))?,
                    _ => continue,
                }
            } else if let Some(suite) = runner.clone() {
                // A failing runner may stop at its first failure.
                suite
            } else {
                continue;
            };
            suite.name.clone_from(&step);
            ids.insert(step.clone(), name.clone());
            recipe.steps.push(suite);
        }
        let mut needed = BTreeSet::new();
        if include(recipe, &step, &mut needed) {
            selected.extend(needed);
        }
    }
    Ok(selected.into_iter().collect())
}

#[test]
fn select_only_the_program_and_its_prerequisites() {
    let mut recipe = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "setup"
run = "tests/setup"
[[step]]
name = "other"
run = "tests/other"
[[step]]
name = "suite"
run = "tests/suite"
needs = ["step:setup"]
env = { HGL_AI_RETRY_PROGRAMS = "1" }
"#,
    )
    .unwrap();
    let mut ids = BTreeMap::new();
    let dir = tempfile::tempdir().unwrap();
    let only = select(&mut recipe, dir.path(), &["crate:lists".into()], &mut ids).unwrap();
    assert_eq!(only, ["program-0", "setup"]);
    assert_eq!(ids["program-0"], "crate:lists");
}

// A packed step can bundle several executables behind one extraction.
// Recognize the literal layout only. Keep the step's parser, limits and
// environment on each program and perform the extraction once per pack.
#[cfg(unix)]
fn archive_command(script: &str) -> Option<(&str, &str, Vec<&str>)> {
    let mut parts = script.split(" && ");
    let tar = parts.next()?.strip_prefix("tar -xf artifacts/")?;
    let cwd = parts.next()?.strip_prefix("cd ")?;
    let safe = |path: &str| {
        path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        })
    };
    let names = parts
        .map(|cmd| cmd.strip_prefix("tests/"))
        .collect::<Option<Vec<_>>>()?;
    (safe(tar) && safe(cwd) && !names.is_empty() && names.iter().all(|s| crate::recipe::name_ok(s)))
        .then_some((tar, cwd, names))
}

#[cfg(unix)]
fn expand(mut pack: Pack, cancel: &Cancel) -> Result<Pack> {
    let root = pack.dir.path();
    let manifest = root.join(TESTS);
    if !pack.files.contains_key(&manifest) {
        return Ok(pack);
    }
    let recipe = Recipe::parse(&crate::recipe::read(&manifest)?)?;
    let platform = crate::build::Platform::current().context("unknown tester platform")?;
    let mut done = BTreeSet::new();
    for step in &recipe.steps {
        if step.cwd != "." || !step.applies(platform) || !step.on_arch(Some(std::env::consts::ARCH))
        {
            continue;
        }
        let Some((tar, _, _)) = step.run_for(platform).and_then(archive_command) else {
            continue;
        };
        if !done.insert(tar) {
            continue;
        }
        let source = root.join("artifacts").join(tar);
        ensure!(pack.files.contains_key(&source), MissingPack);
        let tree = resource::archive::unpack(root, &source, cancel)?;
        let mut dirs = vec![tree.path().to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                ensure!(!cancel.is_cancelled(), "ended");
                let path = entry?.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let rel = path.strip_prefix(tree.path())?;
                ensure!(
                    !rel.starts_with("artifacts") && rel != Path::new("tests.toml"),
                    "archive overlaps pack"
                );
                let target = root.join("artifacts/pack").join(rel);
                fs::create_dir_all(target.parent().unwrap())?;
                ensure!(!target.try_exists()?, "duplicate test input");
                fs::rename(path, &target)?;
                let mut hash = Sha256::new();
                std::io::copy(&mut fs::File::open(&target)?, &mut hash)?;
                pack.files.insert(target, hash.finalize().into());
            }
        }
        pack.files.remove(&source);
        fs::remove_file(source)?;
    }
    Ok(pack)
}

#[cfg(unix)]
fn split_archives(recipe: &mut Recipe, platform: crate::build::Platform) -> Result<()> {
    let mut expanded = BTreeMap::new();
    let mut steps = Vec::new();
    for mut step in std::mem::take(&mut recipe.steps) {
        if !step.applies(platform) || !step.on_arch(Some(std::env::consts::ARCH)) {
            steps.push(step);
            continue;
        }
        let script = step.run_for(platform).unwrap().to_owned();
        if step.cwd == "."
            && let Some((_, cwd, names)) = archive_command(&script)
        {
            expanded.insert(step.name.clone(), cwd.to_owned());
            for name in names {
                let mut program = step.clone();
                program.name = name.into();
                program.run = crate::recipe::Run::One(format!("cd {cwd} && tests/{name}"));
                program.needs.retain(|n| n != "tool:tar");
                steps.push(program);
            }
        } else {
            // A later program in the same extracted directory already
            // has its inputs. No sibling test needs to run to unpack them.
            step.needs.retain(|need| {
                let dep = need.strip_prefix("step:").unwrap_or(need);
                expanded
                    .get(dep)
                    .is_none_or(|cwd| !script.starts_with(&format!("cd {cwd} && tests/")))
            });
            steps.push(step);
        }
    }
    let mut seen = BTreeSet::new();
    ensure!(
        steps.iter().all(|s| seen.insert(&s.name)),
        "ambiguous packed program"
    );
    recipe.steps = steps;
    Ok(())
}

#[cfg(unix)]
#[test]
fn selecting_a_program_in_a_tar_does_not_run_its_siblings() {
    let mut recipe = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "unit"
run = "tar -xf artifacts/build/tests.tar && cd unit && tests/lib && tests/unit"
[[step]]
name = "contracts"
needs = ["step:unit"]
run = "cd unit && tests/contracts"
"#,
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let only = select(
        &mut recipe,
        dir.path(),
        &["lib".into(), "contracts".into()],
        &mut BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(only, ["contracts", "lib"]);
}
