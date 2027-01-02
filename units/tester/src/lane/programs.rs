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
pub(super) struct Packs(Arc<Mutex<Entries>>);

impl Packs {
    fn slot(
        &self,
        key: [u8; 32],
        until: hgl_ai_kit::Time,
        clock: Arc<dyn hgl_ai_kit::Clock>,
    ) -> Slot {
        let mut entries = self.0.lock().unwrap();
        if let Some((end, slot)) = entries.get_mut(&key)
            && *end > clock.now()
        {
            *end = (*end).max(until);
            return slot.clone();
        }
        let slot = Slot::default();
        entries.insert(key, (until, slot.clone()));
        let weak = Arc::downgrade(&self.0);
        let owner = Arc::downgrade(&slot);
        tokio::spawn(async move {
            let mut end = until;
            loop {
                clock.until(end).await;
                let Some(cache) = weak.upgrade() else { return };
                let expired = {
                    let mut entries = cache.lock().unwrap();
                    let Some((current, slot)) = entries.get(&key) else {
                        return;
                    };
                    if !owner.ptr_eq(&Arc::downgrade(slot)) {
                        return;
                    }
                    if *current > clock.now() {
                        end = *current;
                        continue;
                    }
                    entries.remove(&key)
                };
                let _ = tokio::task::spawn_blocking(move || drop(expired)).await;
                return;
            }
        });
        slot
    }
}

// The builder may keep serving pieces after a release. The final piece
// marks the boundary after which this request may use its private copy.
async fn copied(h: &dyn Hub, b: &Value, until: hgl_ai_kit::Time) -> Result<()> {
    let name = format!("{BUILDS}{}", field(b, "id")?);
    let current = h.doc_get(&name).await?.context(MissingPack)?.value;
    ensure!(
        current.get("reservation_ended").is_none() && h.clock().now() < until,
        MissingPack
    );
    ensure!(
        [
            "id",
            "status",
            "tree",
            "host",
            "steps",
            "reused",
            "compile_only",
            "proof",
            "replaced"
        ]
        .iter()
        .all(|k| current[k] == b[k]),
        "build changed during transfer"
    );
    Ok(())
}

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
        mut pieces: Pieces<'_>,
        dest: &Path,
        inputs: &mut BTreeMap<PathBuf, [u8; 32]>,
        cancel: &Cancel,
        send: &tokio::sync::watch::Sender<Value>,
    ) -> Result<u64> {
        let b = pieces.build;
        let until = b["compile_only"]["keep"]["until"]
            .as_str()
            .and_then(hgl_ai_kit::clock::parse_stamp);
        let h = pieces.hub;
        if let Some(until) = until {
            ensure!(h.clock().now() < until, MissingPack);
        }
        let items = pieces.inventory(Some(cancel)).await?;
        ensure!(!items.is_empty(), MissingPack);
        let slot = if let Some(until) = until {
            let mut sorted = items.clone();
            sorted.sort_unstable();
            let maker = b["reused"]["from"].as_str().unwrap_or(field(b, "id")?);
            let identity = json!([
                maker,
                artifact_host(b)?,
                b["repo"],
                b["unit"],
                b["platform"],
                b["arch"],
                sorted
            ]);
            let key = Sha256::digest(serde_json::to_vec(&identity)?).into();
            self.packs.slot(key, until, h.clock())
        } else {
            Slot::default()
        };
        let mut initialized = false;
        let pack = slot
            .get_or_try_init(|| async {
                let dir = self.program_dir()?;
                let mut files = BTreeMap::new();
                fetch_items(pieces, dir.path(), &mut files, cancel, send, items).await?;
                if let Some(end) = until {
                    copied(h, b, end).await?;
                }
                initialized = true;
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
        // Another request may have initialized the slot while we waited.
        if !initialized && let Some(end) = until {
            copied(h, b, end).await?;
        }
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
fn include(
    recipe: &Recipe,
    name: &str,
    selected: &mut BTreeSet<String>,
    platform: crate::build::Platform,
) -> bool {
    if !selected.insert(name.to_owned()) {
        return true;
    }
    let Some(step) = recipe.steps.iter().find(|s| s.name == name) else {
        return false;
    };
    step.applies(platform)
        && step.on_arch(Some(std::env::consts::ARCH))
        && step.needs().into_iter().all(|need| match need {
            Need::Step(dep) => include(recipe, &dep, selected, platform),
            _ => true,
        })
}

pub(super) fn select(
    recipe: &mut Recipe,
    pack: &Path,
    names: &[String],
    ids: &mut BTreeMap<String, Vec<String>>,
) -> Result<Vec<String>> {
    let platform = crate::build::Platform::current().context("unknown tester platform")?;
    select_for(recipe, pack, names, ids, platform)
}

fn reports_ids(step: &crate::recipe::Step) -> bool {
    step.env
        .get(driver::test_retry::MODE)
        .is_some_and(|v| v == "1")
}

fn add_entry(recipe: &mut Recipe, mut entry: crate::recipe::Step, i: usize) -> String {
    let mut step = format!("program-{i}");
    let mut suffix = 0;
    while recipe.steps.iter().any(|s| s.name == step) {
        suffix += 1;
        step = format!("program-{i}-{suffix}");
    }
    entry.name.clone_from(&step);
    recipe.steps.push(entry);
    step
}

fn windows_key(name: &str) -> String {
    let mut key = name.to_ascii_lowercase();
    if key.ends_with(".exe") {
        key.truncate(key.len() - 4);
    }
    key
}

fn select_for(
    recipe: &mut Recipe,
    pack: &Path,
    names: &[String],
    ids: &mut BTreeMap<String, Vec<String>>,
    platform: crate::build::Platform,
) -> Result<Vec<String>> {
    let mut selected = BTreeSet::new();
    let windows = platform == crate::build::Platform::Windows;
    let mut binaries = match platform {
        crate::build::Platform::Windows => windows_programs(recipe),
        #[cfg(unix)]
        _ => index_programs(recipe, platform)?,
        #[cfg(windows)]
        _ => bail!("unsupported tester platform"),
    };
    let mut runners = recipe.steps.iter().filter(|s| {
        s.applies(platform)
            && (!windows || s.run_for(platform).and_then(windows_call).is_some())
            && s.on_arch(Some(std::env::consts::ARCH))
            && reports_ids(s)
    });
    let runner = runners.next().cloned().filter(|_| runners.next().is_none());
    for (i, name) in names.iter().enumerate() {
        // Only an executable or a runner's explicit report identifies a
        // program. A step name is just an edge in the dependency graph.
        let key = if windows {
            windows_key(name)
        } else {
            name.clone()
        };
        let step = if let Some(matches) = binaries.get(&key) {
            let [one] = matches.as_slice() else { continue };
            // File aliases share an exit status. Runner IDs each need a
            // separate invocation with that exact ID and its own report.
            if ids.contains_key(one)
                && let Some(entry) = recipe
                    .steps
                    .iter()
                    .find(|s| &s.name == one && reports_ids(s))
                    .cloned()
            {
                add_entry(recipe, entry, i)
            } else {
                one.clone()
            }
        } else {
            let path = format!("tests/{key}");
            let literal = name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_:.-".contains(&b));
            let path = if windows && literal && pack.join(format!("{path}.exe")).is_file() {
                format!("{path}.exe")
            } else {
                path
            };
            let raw = literal && pack.join(&path).is_file();
            let entry = if raw {
                let run = if windows { format!("& ./{path}") } else { path };
                serde_json::from_value(json!({"name":"entry","run":run}))?
            } else if let Some(suite) = runner.clone() {
                suite
            } else {
                continue;
            };
            let step = add_entry(recipe, entry, i);
            if raw && windows {
                binaries.insert(key, vec![step.clone()]);
            }
            step
        };
        let mut needed = BTreeSet::new();
        if include(recipe, &step, &mut needed, platform) {
            ids.entry(step).or_default().push(name.clone());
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
run = { default = "tests/suite", windows = "& ./tests/suite.exe" }
needs = ["step:setup"]
env = { HGL_AI_RETRY_PROGRAMS = "1" }
"#,
    )
    .unwrap();
    let mut ids = BTreeMap::new();
    let dir = tempfile::tempdir().unwrap();
    let only = select(
        &mut recipe,
        dir.path(),
        &["crate:lists".into(), "suite".into()],
        &mut ids,
    )
    .unwrap();
    assert_eq!(only, ["program-0", "setup", "suite"]);
    assert_eq!(ids["program-0"], ["crate:lists"]);
    assert_eq!(ids["suite"], ["suite"]);
    assert!(!ids.contains_key("setup"));
}

fn binary_name(path: &Path) -> Option<&str> {
    if path.parent()?.file_name()? != "tests" {
        return None;
    }
    path.file_name()?.to_str()
}

// Only a single literal invocation has an exit status attributable to
// the named binary. A quoted PowerShell path requires the call operator.
fn windows_call(script: &str) -> Option<&str> {
    static CALL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"\A(?:&[ \t]+(?:'([a-zA-Z0-9_./\\ -]+)'|"([a-zA-Z0-9_./\\ -]+)")"#,
            r#"|(?:&[ \t]+)?([a-zA-Z0-9_./\\-]+))"#,
            r#"(?:[ \t]+(?:[a-zA-Z0-9_./\\:=+-]+|'[^'\r\n]*'|"[^"$\x60\r\n]*"))*\z"#,
        ))
        .unwrap()
    });
    let captures = CALL.captures(script.trim())?;
    let token = captures
        .get(1)
        .or_else(|| captures.get(2))
        .or_else(|| captures.get(3))?
        .as_str();
    token.contains(['/', '\\']).then_some(token)
}

fn windows_programs(recipe: &Recipe) -> BTreeMap<String, Vec<String>> {
    let platform = crate::build::Platform::Windows;
    let mut index = BTreeMap::<String, Vec<String>>::new();
    for step in &recipe.steps {
        if !step.applies(platform) || !step.on_arch(Some(std::env::consts::ARCH)) {
            continue;
        }
        let script = step.run_for(platform).unwrap();
        let cwd = PathBuf::from(step.cwd.replace('\\', "/").to_ascii_lowercase());
        if let Some(token) = windows_call(script) {
            if let Some(name) =
                binary_name(&cwd.join(token.replace('\\', "/").to_ascii_lowercase()))
            {
                index
                    .entry(windows_key(name))
                    .or_default()
                    .push(step.name.clone());
            }
        } else {
            // Never bypass a compound declaration via the bare-file fallback.
            for token in script.split(|c: char| !c.is_ascii_alphanumeric() && !"._-/\\".contains(c))
            {
                if let Some(name) =
                    binary_name(&cwd.join(token.replace('\\', "/").to_ascii_lowercase()))
                {
                    index.entry(windows_key(name)).or_default();
                }
            }
        }
    }
    index
}

#[cfg(unix)]
struct Layout {
    archives: Vec<(PathBuf, PathBuf)>,
    commands: Vec<(Vec<String>, Option<String>)>,
}

#[cfg(unix)]
fn transfer_path(path: &Path) -> PathBuf {
    if path.starts_with("artifacts") {
        path.to_owned()
    } else {
        Path::new("artifacts/pack").join(path)
    }
}

// Resolve the same relative paths the executor sees. Initial extraction
// belongs to the cached pack even when the recipe changes directory first.
#[cfg(unix)]
fn layout(step: &crate::recipe::Step, platform: crate::build::Platform) -> Option<Layout> {
    if !step.applies(platform) || !step.on_arch(Some(std::env::consts::ARCH)) {
        return None;
    }
    let parts = crate::exec::local::packed_command(step.run_for(platform)?).ok()?;
    let mut cwd = PathBuf::from(&step.cwd);
    let mut archives = Vec::new();
    let mut commands = Vec::new();
    let mut started = false;
    for args in parts {
        let binary = match args[0].as_str() {
            "cd" => {
                cwd.push(&args[1]);
                None
            }
            "tar" if !started => {
                let dir: PathBuf = cwd
                    .components()
                    .filter(|c| *c != std::path::Component::CurDir)
                    .collect();
                // Additional outputs move under pack/artifacts only after
                // expansion. Resolve input and output in the transfer tree.
                archives.push((transfer_path(&dir.join(&args[2])), transfer_path(&dir)));
                continue;
            }
            "tar" => None,
            path => {
                started = true;
                binary_name(&cwd.join(path)).map(str::to_owned)
            }
        };
        commands.push((args, binary));
    }
    Some(Layout { archives, commands })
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
        let Some(layout) = layout(step, platform) else {
            continue;
        };
        for (tar, cwd) in layout.archives {
            let source = root.join(tar);
            if !done.insert(source.clone()) {
                continue;
            }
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
                    let target = root.join(&cwd).join(rel);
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
    }
    Ok(pack)
}

#[cfg(unix)]
fn index_programs(
    recipe: &mut Recipe,
    platform: crate::build::Platform,
) -> Result<BTreeMap<String, Vec<String>>> {
    let mut index = BTreeMap::<String, Vec<String>>::new();
    let mut groups = BTreeMap::new();
    let mut used: BTreeSet<_> = recipe.steps.iter().map(|s| s.name.clone()).collect();
    let mut serial = 0;
    let mut fresh = || loop {
        let name = format!("packed-{serial}");
        serial += 1;
        if used.insert(name.clone()) {
            break name;
        }
    };
    for step in std::mem::take(&mut recipe.steps) {
        let Some(layout) = layout(&step, platform) else {
            recipe.steps.push(step);
            continue;
        };
        let mut step = step;
        if !layout.archives.is_empty() && !layout.commands.iter().any(|(a, _)| a[0] == "tar") {
            step.needs.retain(|n| n != "tool:tar");
        }
        // Keep setup, changes of directory and late extraction in the
        // same launcher as the selected program. Only sibling tests are
        // omitted. The launcher confirms whether the last command ran.
        let mut prefix = Vec::new();
        let mut members = Vec::new();
        let mut commands = layout.commands.into_iter().peekable();
        while let Some((args, binary)) = commands.next() {
            let command = shlex::try_join(args.iter().map(String::as_str))?;
            if binary.is_none() && commands.peek().is_some() {
                prefix.push(command);
                continue;
            }
            let mut program = step.clone();
            if !members.is_empty() {
                program.name = fresh();
            }
            let script = prefix
                .iter()
                .cloned()
                .chain([command])
                .collect::<Vec<_>>()
                .join(" && ");
            program.run = crate::recipe::Run::One(script);
            if let Some(name) = binary {
                index.entry(name).or_default().push(program.name.clone());
            }
            members.push(program.name.clone());
            recipe.steps.push(program);
        }
        if members.len() > 1 {
            groups.insert(step.name, members);
        }
    }
    // A dependency on a whole step still requires its declared work.
    // Selecting a member directly has no such dependency on its siblings.
    for step in &mut recipe.steps {
        for need in step.needs() {
            if let Need::Step(dep) = need
                && let Some(members) = groups.get(&dep)
            {
                step.needs
                    .extend(members.iter().skip(1).map(|name| format!("step:{name}")));
            }
        }
    }
    Ok(index)
}

#[cfg(unix)]
#[test]
fn selecting_a_program_in_a_tar_does_not_run_its_siblings() {
    let mut recipe = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "unit"
run = "tar -xf artifacts/build/tests.tar && cd unit && tests/lib --flag && tests/unit"
[[step]]
name = "contracts"
needs = ["step:unit"]
run = "cd unit && tests/contracts"
"#,
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, expected) in [
        ("lib", vec!["tests/lib", "--flag"]),
        ("unit", vec!["tests/unit"]),
    ] {
        let mut selected = recipe.clone();
        let only = select(
            &mut selected,
            dir.path(),
            &[name.into()],
            &mut BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(only.len(), 1);
        let command = selected
            .steps
            .iter()
            .find(|s| s.name == only[0])
            .unwrap()
            .run_for(crate::build::Platform::current().unwrap())
            .unwrap();
        let parts = crate::exec::local::packed_command(command).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1], expected);
    }
    let mut ids = BTreeMap::new();
    let only = select(&mut recipe, dir.path(), &["contracts".into()], &mut ids).unwrap();
    assert_eq!(only.len(), 3);
    assert_eq!(
        ids,
        BTreeMap::from([("contracts".into(), vec![String::from("contracts")])])
    );
}

#[cfg(unix)]
#[test]
fn binary_aliases_share_setup_and_step_names_are_not_programs() {
    let mut recipe = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "seed"
run = "tests/seed"
[[step]]
name = "setup"
needs = ["step:seed"]
run = "tar -xf artifacts/build/tests.tar && cd unit && 'tests/init' --flag"
[[step]]
name = "check"
needs = ["step:setup"]
run = "cd unit && tests/check"
"#,
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut ids = BTreeMap::new();
    let only = select(
        &mut recipe,
        dir.path(),
        &["setup".into(), "init".into(), "check".into()],
        &mut ids,
    )
    .unwrap();
    assert_eq!(only, ["check", "seed", "setup"]);
    assert_eq!(ids["setup"], ["init"]);
    assert_eq!(ids["check"], ["check"]);
    assert_eq!(ids.len(), 2);
}

#[cfg(unix)]
#[test]
fn working_directories_and_ordered_setup_survive_selection() {
    let mut recipe = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "setup"
run = "bin/seed && bin/prepare"
[[step]]
name = "one"
run = "cd tests && ./check --flag"
needs = ["step:setup"]
[[step]]
name = "two"
cwd = "tests"
run = "./verify --other"
needs = ["step:setup"]
"#,
    )
    .unwrap();
    let mut ids = BTreeMap::new();
    let dir = tempfile::tempdir().unwrap();
    let selected = select(
        &mut recipe,
        dir.path(),
        &["check".into(), "verify".into()],
        &mut ids,
    )
    .unwrap();
    assert_eq!(selected, ["one", "setup", "two"]);
    assert_eq!(ids["one"], ["check"]);
    assert_eq!(ids["two"], ["verify"]);
    let platform = crate::build::Platform::current().unwrap();
    let args: Vec<_> = recipe
        .steps
        .iter()
        .map(|s| crate::exec::local::packed_command(s.run_for(platform).unwrap()).unwrap())
        .collect();
    assert_eq!(args[0].len(), 2);
    assert_eq!(args[0][0], ["bin/seed"]);
    assert_eq!(args[0][1], ["bin/prepare"]);
    assert_eq!(args[1][1], ["./check", "--flag"]);
    assert_eq!(args[2][0], ["./verify", "--other"]);
}

#[test]
fn windows_program_mapping_keeps_the_powershell_invocation() {
    let mut recipe = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "prepare"
run = "bin/setup"
[[step]]
name = "suite"
run.windows = "& ./Tests/Example.EXE --flag"
needs = ["step:prepare"]
"#,
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut ids = BTreeMap::new();
    fs::create_dir(dir.path().join("tests")).unwrap();
    fs::write(dir.path().join("tests/example.exe"), []).unwrap();
    let selected = select_for(
        &mut recipe,
        dir.path(),
        &["EXAMPLE.exe".into(), "example".into()],
        &mut ids,
        crate::build::Platform::Windows,
    )
    .unwrap();
    assert_eq!(selected, ["prepare", "suite"]);
    assert_eq!(ids["suite"], ["EXAMPLE.exe", "example"]);
    assert_eq!(
        recipe.steps[1].run_for(crate::build::Platform::Windows),
        Some("& ./Tests/Example.EXE --flag")
    );
}

#[cfg(unix)]
#[test]
fn archive_after_cd_is_required_and_extracted_before_selection() {
    for (cwd, archive, target, present) in [
        (
            ".",
            "artifacts/build/tests.tar",
            "artifacts/pack/version",
            false,
        ),
        (
            ".",
            "artifacts/build/tests.tar",
            "artifacts/pack/version",
            true,
        ),
        (
            "artifacts/build",
            "artifacts/tests.tar",
            "artifacts/build/version",
            true,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(TESTS);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            format!(
                r#"
repo = "demo"
[[step]]
name = "suite"
run = "cd {cwd} && tar -xf {archive} && tests/a && tests/b"
"#
            ),
        )
        .unwrap();
        let mut files = BTreeMap::from([(file.clone(), [0; 32])]);
        let source = dir.path().join(cwd).join(archive);
        if present {
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(&source, resource::archive::fixture()).unwrap();
            files.insert(source.clone(), [0; 32]);
        }
        let expanded = expand(Pack { dir, files }, &Cancel::default());
        if !present {
            assert!(expanded.is_err_and(|e| e.is::<MissingPack>()));
            continue;
        }
        let pack = expanded.unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(pack.dir.path().join(target)).unwrap(), b"one");
        let mut recipe = Recipe::parse(&crate::recipe::read(&file).unwrap()).unwrap();
        let platform = crate::build::Platform::current().unwrap();
        let index = index_programs(&mut recipe, platform).unwrap();
        assert_eq!(index.len(), 2);
        for step in recipe.steps {
            let args = crate::exec::local::packed_command(step.run_for(platform).unwrap()).unwrap();
            assert_eq!(args.len(), 2);
            assert_eq!(args[0], ["cd", cwd]);
            assert!(args[1][0].starts_with("tests/"));
        }
    }
}

#[cfg(unix)]
#[test]
fn selected_program_keeps_inline_setup_and_extraction_in_its_workspace() {
    let mut recipe = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "suite"
run = "bin/prepare && tar -xf artifacts/build/tests.tar && cd tests && ./check && ./other"
"#,
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut ids = BTreeMap::new();
    let only = select(
        &mut recipe,
        dir.path(),
        &["check".into(), "other".into()],
        &mut ids,
    )
    .unwrap();
    assert_eq!(only.len(), 2);
    assert_eq!(recipe.steps.len(), 2);
    for test in &recipe.steps {
        let args = crate::exec::local::packed_command(
            test.run_for(crate::build::Platform::current().unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(args.len(), 4);
        assert_eq!(args[0], ["bin/prepare"]);
        assert_eq!(args[1], ["tar", "-xf", "artifacts/build/tests.tar"]);
        assert_eq!(args[2], ["cd", "tests"]);
        assert_eq!(args[3][0], format!("./{}", ids[&test.name][0]));
    }
}

#[test]
fn windows_never_attributes_a_script_or_a_string_to_one_program() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("tests")).unwrap();
    fs::write(dir.path().join("tests/a.exe"), []).unwrap();
    for script in [
        "& ./tests/a.exe --flag\n& ./tests/b.exe",
        "& ./TESTS/A.EXE; exit 0",
        "'./tests/a.exe'",
        "& ./tests/a.exe $(other)",
    ] {
        let mut recipe =
            Recipe::parse("repo='demo'\n[[step]]\nname='suite'\nrun='tests/a'").unwrap();
        recipe.steps[0].run = crate::recipe::Run::One(script.into());
        recipe.steps[0]
            .env
            .insert(driver::test_retry::MODE.into(), "1".into());
        let mut ids = BTreeMap::new();
        let only = select_for(
            &mut recipe,
            dir.path(),
            &["a".into(), "a.exe".into(), "reported".into()],
            &mut ids,
            crate::build::Platform::Windows,
        )
        .unwrap();
        assert!(only.is_empty(), "{script}");
        assert!(ids.is_empty());
    }
}

#[test]
fn windows_runner_ids_are_exact_even_when_they_look_like_aliases() {
    let recipe = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "prepare"
run = "bin/setup"
[[step]]
name = "runner"
run.windows = "& ./tests/suite.exe --flag"
needs = ["step:prepare"]
env = { HGL_AI_RETRY_PROGRAMS = "1" }
"#,
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    for names in [
        ["suite", "suite.exe", "SUITE"],
        ["SUITE", "suite.exe", "suite"],
    ] {
        let mut recipe = recipe.clone();
        let mut ids = BTreeMap::new();
        let selected = select_for(
            &mut recipe,
            dir.path(),
            &names.map(String::from),
            &mut ids,
            crate::build::Platform::Windows,
        )
        .unwrap();
        assert_eq!(selected.len(), 4);
        assert_eq!(ids.len(), 3);
        for name in names {
            let step = recipe
                .steps
                .iter()
                .find(|s| ids.get(&s.name).is_some_and(|v| v.as_slice() == [name]))
                .unwrap();
            assert!(step.needs().contains(&Need::Step("prepare".into())));
            assert_eq!(
                step.run_for(crate::build::Platform::Windows),
                Some("& ./tests/suite.exe --flag")
            );
        }
    }
}
