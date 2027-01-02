//! Artifacts live outside the tree and outside the step's writable roots.
//! Stage the entire build privately, publish by one rename.
use crate::{
    build::{StepStatus, StepSummary, Summary},
    exec::{ArtifactTarget, Cancel, Collected, Spent, Tries},
    lane::{Lane, Prepared},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, BufRead, BufReader, Read},
    path::Path,
};
mod area;

// Resolve in the Git tree. No checkout symlink is ever followed, even
// if a step replaced the working copy of the link or its target.
fn tracked_target(lane: &Lane, src: &str, dir: &str, link: &str) -> Result<String> {
    let mut path = link.to_owned();
    let mut visited = BTreeSet::new();
    loop {
        ensure!(
            visited.len() < 40 && visited.insert(path.clone()),
            "cyclic test link"
        );
        let target = lane.git(
            src,
            &[
                "show",
                &format!("HEAD:{}", crate::unit::path_in(dir, &path)),
            ],
        )?;
        ensure!(
            !target.starts_with('/') && !target.contains(['\\', '*', '?', ':', '\n', '\r']),
            "invalid test link"
        );
        let mut parts: Vec<_> = path.split('/').collect();
        parts.pop();
        for component in target.split('/') {
            match component {
                "" | "." => {}
                ".." => {
                    parts.pop().context("test link leaves unit")?;
                }
                value => parts.push(value),
            }
        }
        path = parts.join("/");
        let item = lane.git(
            src,
            &[
                "--literal-pathspecs",
                "ls-tree",
                "HEAD",
                "--",
                &crate::unit::path_in(dir, &path),
            ],
        )?;
        if item.starts_with("100") {
            return Ok(path);
        }
        ensure!(
            item.starts_with("120000 blob "),
            "test link needs a tracked file"
        );
    }
}

/// The directory `base` below `dir`, from the root. An executor compares it with the path of
/// each file it finds, so it has no slash at its end and is never empty.
fn directory_in(dir: &str, base: &str) -> String {
    if base.is_empty() {
        dir.into()
    } else {
        crate::unit::path_in(dir, base)
    }
}

#[cfg(test)]
fn directory(unit: &str, base: &str) -> String {
    directory_in(&crate::unit::dir(unit), base)
}

/// The files left out, for an error about one that is not there.
fn why(got: &Collected) -> String {
    got.why().map(|why| format!(": {why}")).unwrap_or_default()
}

fn host_well(got: &Collected) -> Result<()> {
    got.fault().map_or(Ok(()), |fault| Err(fault.into()))
}

/// The program that deploy starts as a service, by its Cargo name, and the commit that its
/// `up` must name. The unit is a service where the landed commit gives it a hub identity.
/// A command has no `up`, and need not have the commit in it.
fn stamped_service(job: &Prepared) -> Result<Option<(String, &str)>> {
    let (Some(stamp), Some(files), Some(unit)) = (&job.stamp, &job.files, &job.recipe.unit) else {
        return Ok(None);
    };
    let path = format!("contracts/{unit}/hub.toml");
    let Some(text) = files.get(&path) else {
        return Ok(None);
    };
    let hub: toml::Table = toml::from_str(text).with_context(|| format!("cannot read {path}"))?;
    Ok(hub
        .contains_key("identity")
        .then(|| (format!("hgl-ai-{unit}"), stamp.as_str())))
}

/// Whether `from` has `text` in it. A program can have hundreds of megabytes.
fn holds(mut from: impl Read, text: &[u8]) -> io::Result<bool> {
    let mut seen = Vec::new();
    loop {
        // The end of the last part can be the start of the text.
        seen.drain(..seen.len().saturating_sub(text.len() - 1));
        if from.by_ref().take(1 << 20).read_to_end(&mut seen)? == 0 {
            return Ok(false);
        }
        if seen.windows(text.len()).any(|part| part == text) {
            return Ok(true);
        }
    }
}

/// Refuse the program `name` of a service without the commit. No recipe's `env` sets the
/// stamp, but a script can (hgl-ai#3522).
fn check_stamp(service: Option<&(String, &str)>, name: &str, file: &Path) -> Result<()> {
    if let Some((_, stamp)) = service.filter(|(program, _)| program == name) {
        ensure!(
            holds(fs::File::open(file)?, stamp.as_bytes())?,
            "{name} was not compiled with {}={stamp}: does a script of the recipe change it?",
            crate::driver::STAMP_ENV
        );
    }
    Ok(())
}

pub(crate) fn cargo_executable(message: &Value) -> Option<&str> {
    if message["reason"] == "compiler-artifact" {
        message["executable"].as_str()
    } else {
        None
    }
}

const STAGING: &str = ".pack-";

pub(crate) fn lock_stage(path: &Path) -> io::Result<Option<crate::lock::FileLock>> {
    let mut file = match fs::File::open(path) {
        Ok(file) => Some(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(crate::lock::FileLock::try_file(&mut file)?.filter(|lock| lock.is_at(path)))
}

/// A successor can see the directory between creation and locking. If it
/// claimed that empty directory first, start again before writing anything.
pub(crate) fn stage(root: &Path, id: &str) -> Result<(tempfile::TempDir, crate::lock::FileLock)> {
    crate::build::check_build_id(id)?;
    loop {
        let dir = tempfile::Builder::new()
            .prefix(&format!("{STAGING}{id}-"))
            .tempdir_in(root)?;
        if let Some(writer) = lock_stage(dir.path())? {
            return Ok((dir, writer));
        }
    }
}

/// Only named staging directories participate. Old anonymous temporary
/// directories carry no proof of ownership and may still have a writer.
pub(crate) fn reclaim_stages(lane: &Lane, eligible: impl Fn(&str) -> bool) -> io::Result<()> {
    let entries = match fs::read_dir(lane.cfg.root.join("artifacts")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some((id, suffix)) = name
            .to_str()
            .and_then(|s| s.strip_prefix(STAGING))
            .and_then(|s| s.rsplit_once('-'))
        else {
            continue;
        };
        if suffix.is_empty()
            || crate::build::check_build_id(id).is_err()
            || !eligible(id)
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let path = entry.path();
        let Some(_guard) = lock_stage(&path)? else {
            continue;
        };
        // The lock dies with the builder. A resource command can outlive it
        // and still have a writable root below this directory.
        if lane.exec.kind() == "local" {
            let canonical = match path.canonicalize() {
                Ok(dir) => dir,
                Err(error) => {
                    tracing::warn!(%id, %error, "cannot resolve pack path");
                    continue;
                }
            };
            let Some(dir) = canonical.to_str() else {
                tracing::warn!(%id, "cannot check non-UTF-8 pack path");
                continue;
            };
            if let Err(error) = lane.exec.settle(Some(dir)) {
                tracing::warn!(%id, ?error, "cannot prove pack writer has ended");
                continue;
            }
        }
        if let Err(error) = crate::exec::local::remove_dir(&path) {
            tracing::warn!(%id, ?error, "cannot remove abandoned pack");
        }
    }
    Ok(())
}

pub(crate) fn pack(
    lane: &Lane,
    job: &Prepared,
    s: &mut Summary,
    cancel: &Cancel,
    staged: Option<crate::exec::resource::Staged>,
) -> Result<()> {
    let check = || {
        ensure!(!cancel.is_cancelled(), "packing ended");
        Ok::<_, anyhow::Error>(())
    };
    check()?;
    let root = lane.cfg.root.join("artifacts");
    fs::create_dir_all(&root)?;
    let mut tries = Tries::new(job.opts.waits.clone());
    let (stage, _writer) = stage(&root, &s.id)?;
    let tmp = tempfile::tempdir_in(stage.path())?;
    let mut names = BTreeSet::new();
    let mut programs = BTreeMap::new();
    let service = stamped_service(job)?;
    for row in &s.steps {
        if row.status != StepStatus::Pass {
            continue;
        }
        let Some(step) = job.recipe.steps.iter().find(|step| step.name == row.name) else {
            continue;
        };
        ensure!(
            step.artifacts.is_empty() || !row.artifacts.is_empty(),
            "{} made no declared artifacts",
            step.name
        );
        for path in &row.artifacts {
            check()?;
            ensure!(
                !path.contains(['\n', '\r']),
                "artifact name has a line break"
            );
            let relative = path
                .strip_prefix("artifacts/")
                .context("invalid artifact name")?;
            ensure!(
                relative.split('/').all(|s| !matches!(s, "" | "." | "..")),
                "unsafe artifact"
            );
            let dest = tmp.path().join(relative);
            fs::create_dir_all(dest.parent().unwrap())?;
            fs::copy(job.opts.log_dir.join(path), &dest)?;
            // Deploy can start a declared file too.
            let name = relative.rsplit('/').next().unwrap();
            check_stamp(service.as_ref(), name, &dest)?;
        }
        if let Some(first) = &row.first_attempt {
            let prefix = format!("artifacts/{}@first/", row.name);
            for path in &first.artifacts {
                check()?;
                ensure!(
                    !path.contains(['\n', '\r']) && path.starts_with(&prefix),
                    "invalid failed attempt artifact name"
                );
                let relative = path
                    .strip_prefix("artifacts/")
                    .context("invalid artifact name")?;
                ensure!(
                    relative.split('/').all(|s| !matches!(s, "" | "." | "..")),
                    "unsafe artifact"
                );
                let dest = tmp.path().join(relative);
                fs::create_dir_all(dest.parent().unwrap())?;
                fs::copy(job.opts.log_dir.join(path), &dest)?;
            }
        }
        // Cargo's compiler-artifact messages give exact names, including
        // the hashed test programs. Never search an old target directory.
        let needs_cargo_log = row.log.is_some() || !row.cargo_pack_empty;
        if step.parser == crate::ParserKind::Cargo && needs_cargo_log {
            let f = fs::File::open(job.opts.log_dir.join(format!("{}.log", row.name)))?;
            // A tool that the step runs may print any bytes between them.
            for line in BufReader::new(f).split(b'\n') {
                check()?;
                let Ok(v) = serde_json::from_slice::<Value>(&line?) else {
                    continue;
                };
                let Some(exe) = cargo_executable(&v) else {
                    continue;
                };
                let name = v["target"]["name"]
                    .as_str()
                    .context("unnamed cargo target")?;
                ensure!(
                    name.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                        && !name.is_empty(),
                    "invalid target"
                );
                let exe = exe.replace('\\', "/");
                ensure!(
                    Path::new(&exe).starts_with(job.ws.build.replace('\\', "/"))
                        && !exe.split('/').any(|p| p == ".."),
                    "program outside build directory"
                );
                let (dir, kind) = if v["profile"]["test"] == true {
                    let kind = v["target"]["kind"][0]
                        .as_str()
                        .context("missing test target kind")?;
                    ensure!(crate::recipe::name_ok(kind), "invalid target kind");
                    ("tests", kind)
                } else {
                    ("bin", "")
                };
                let key = (dir, name.to_owned(), kind.to_owned());
                programs
                    .entry(key)
                    .or_insert_with(BTreeSet::new)
                    .insert(exe);
            }
        }
    }
    // Cargo emits in completion order. Give an integration test precedence over
    // a library, then a binary, for the unsuffixed tests/<name> entry point.
    for ((dir, name, kind), executables) in programs.into_iter().rev() {
        for (index, exe) in executables.into_iter().enumerate() {
            let mut rel = format!("pack/{dir}/{name}");
            if dir == "tests" && tmp.path().join(&rel).exists() {
                rel.push_str(&format!(".{kind}"));
            }
            if index > 0 {
                rel = format!("pack/variants/{index}/{dir}/{name}.{kind}")
                    .trim_end_matches('.')
                    .into();
            }
            let dest = tmp.path().join(&rel);
            let staging = tempfile::tempdir_in(stage.path())?;
            fs::create_dir_all(dest.parent().unwrap())?;
            ensure!(!dest.exists(), "duplicate executable {name}");
            let got = lane.exec.collect(
                &job.ws,
                ".",
                &[exe],
                &[],
                ArtifactTarget {
                    dir: staging.path(),
                    below: &[],
                    kept: &[],
                    spent: &mut Default::default(),
                    seen: &mut BTreeSet::new(),
                    limit: job.opts.artifact_limit.get(),
                    again: &mut tries,
                },
                cancel,
            );
            host_well(&got)?;
            ensure!(
                got.files.len() == 1,
                "could not collect {name}{}",
                why(&got)
            );
            if dir == "bin" {
                check_stamp(service.as_ref(), &name, &got.files[0])?;
            }
            fs::rename(&got.files[0], dest)?;
            names.insert(format!("artifacts/{rel}"));
        }
    }
    // Only compiler outputs count. A tracked fixture cannot stand in for a suite.
    let compiled = job
        .compile_archived
        .map(|archived| (names.clone(), archived));
    let unit = job.recipe.unit.as_deref().context("no unit")?;
    // The kit and the contracts have files of the whole repository, by their paths there.
    let is_area = crate::unit::is_area(unit);
    let root_dir = if is_area { "." } else { job.dir.as_str() };
    let of = |path: &str| crate::unit::path_in(root_dir, path);
    let wanted = if is_area {
        area::DATA.map(of).to_vec()
    } else {
        [
            "tests.toml",
            "tests",
            "scripts",
            "rehearsal.toml",
            "rehearsal",
        ]
        .map(of)
        .to_vec()
    };
    // Keep helper and fixture subdirectories intact. Git enumerates
    // tracked paths, the executor opens each one with its no-follow walk.
    let mut args = vec!["ls-tree", "-r", "HEAD", "--"];
    args.extend(wanted.iter().map(String::as_str));
    check()?;
    let list = lane.git(&job.ws.src, &args)?;
    check()?;
    if is_area {
        let plan = job.reviewed.as_ref().context("no reviewed plan")?;
        let on = (lane.exec.platform(), lane.arch.as_str());
        area::check_suites(&plan.tests, on, &names)?;
        area::check_data(&list)?;
        // Main's, whatever the candidate has.
        fs::write(tmp.path().join("pack/tests.toml"), &plan.tests)?;
        names.insert("artifacts/pack/tests.toml".into());
    }
    if let Some(text) = &job.main_tests {
        fs::create_dir_all(tmp.path().join("pack"))?;
        fs::write(tmp.path().join("pack/tests.toml"), text)?;
        names.insert("artifacts/pack/tests.toml".into());
    }
    let mut inventory = BTreeMap::<String, Vec<String>>::new();
    let mut links = BTreeMap::new();
    for entry in list.lines() {
        let (info, path) = entry.split_once('\t').context("invalid Git entry")?;
        let rel = path.strip_prefix(&of("")).context("unexpected test path")?;
        if job.main_tests.is_some() && rel == "tests.toml" {
            continue;
        }
        ensure!(
            rel.split('/').all(|p| !matches!(p, "." | ".." | "")
                && !p.contains(['*', '?', '\\', '\n', '\r'])),
            "invalid script name"
        );
        let (base, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        let patterns = inventory.entry(base.into()).or_default();
        if info.starts_with("120000 blob ") {
            links.insert(rel, tracked_target(lane, &job.ws.src, root_dir, rel)?);
        } else {
            ensure!(info.starts_with("100"), "unsupported tracked test entry");
            patterns.push(name.into());
        }
    }
    for (base, patterns) in inventory {
        let pack = tmp.path().join("pack");
        // tests/<suite>/main.rs gives Cargo a program named <suite>.
        // Preserve its whole source subtree separately from that entry point.
        let dest = match base.strip_prefix("tests/") {
            Some(path)
                if pack
                    .join("tests")
                    .join(path.split('/').next().unwrap())
                    .is_file() =>
            {
                pack.join("test-sources").join(path)
            }
            _ => pack.join(&base),
        };
        ensure!(
            !patterns.iter().any(|name| dest.join(name).exists()),
            "test program name collision"
        );
        for patterns in patterns.chunks(crate::exec::ARTIFACT_FILES) {
            let got = lane.exec.collect(
                &job.ws,
                &directory_in(root_dir, &base),
                patterns,
                &[],
                ArtifactTarget {
                    dir: &dest,
                    below: &[],
                    kept: &[],
                    spent: &mut Spent::each(),
                    seen: &mut BTreeSet::new(),
                    limit: job.opts.artifact_limit.get(),
                    again: &mut tries,
                },
                cancel,
            );
            host_well(&got)?;
            ensure!(
                got.files.len() == patterns.len(),
                "missing test file{}",
                why(&got)
            );
            ensure!(
                patterns.iter().all(|p| dest.join(p).is_file()),
                "wrong test file"
            );
            for file in got.files {
                names.insert(format!(
                    "artifacts/{}",
                    file.strip_prefix(tmp.path())?.display()
                ));
            }
        }
        for (link, source) in &links {
            let (parent, name) = link.rsplit_once('/').unwrap_or(("", link));
            if parent != base {
                continue;
            }
            let staging = tempfile::tempdir_in(stage.path())?;
            let got = lane.exec.collect(
                &job.ws,
                root_dir,
                std::slice::from_ref(source),
                &[],
                ArtifactTarget {
                    dir: staging.path(),
                    below: &[],
                    kept: &[],
                    spent: &mut Default::default(),
                    seen: &mut BTreeSet::new(),
                    limit: job.opts.artifact_limit.get(),
                    again: &mut tries,
                },
                cancel,
            );
            host_well(&got)?;
            let to = dest.join(name);
            ensure!(
                got.files.len() == 1 && !to.exists(),
                "cannot materialize tracked link {link}{}",
                why(&got)
            );
            fs::create_dir_all(&dest)?;
            fs::rename(&got.files[0], &to)?;
            names.insert(format!(
                "artifacts/{}",
                to.strip_prefix(tmp.path())?.display()
            ));
        }
    }
    ensure!(
        names.contains("artifacts/pack/tests.toml"),
        "no release test recipe"
    );
    let started = std::time::Instant::now();
    if let Some((programs, archived)) = compiled {
        // These reviewed scripts check each executable before archiving it.
        let tests = fs::read_to_string(tmp.path().join("pack/tests.toml"))?;
        if !archived.is_empty() {
            let archive = format!("artifacts/compile/{unit}-tests.tar");
            ensure!(
                s.steps.iter().any(|row| row.artifacts.contains(&archive)),
                "missing reviewed producer for {archive}"
            );
        }
        area::verify_programs(
            &tests,
            (lane.exec.platform(), lane.arch.as_str()),
            &programs,
            unit,
            &job.dir,
            archived,
        )?;
    }
    let resources = crate::exec::resource::finish(lane, job, tmp.path(), cancel, staged)?;
    if !resources.is_empty() {
        s.wall_ms = s
            .wall_ms
            .saturating_add(started.elapsed().as_millis() as u64);
        s.ended_at = Some(crate::utc_now_stamp());
    }
    let mut complete = BTreeSet::new();
    for row in &s.steps {
        if row.status != StepStatus::Pass {
            continue;
        }
        for path in row
            .artifacts
            .iter()
            .chain(row.first_attempt.iter().flat_map(|f| f.artifacts.iter()))
        {
            ensure!(
                !path.contains(['\n', '\r'])
                    && path != crate::build::ARTIFACT_INVENTORY
                    && !path.starts_with("artifacts/@resource/"),
                "invalid artifact inventory entry"
            );
            complete.insert(path.clone());
        }
    }
    for path in &names {
        ensure!(
            !path.contains(['\n', '\r'])
                && path != crate::build::ARTIFACT_INVENTORY
                && !path.starts_with("artifacts/@resource/"),
            "invalid artifact inventory entry"
        );
        complete.insert(path.clone());
    }
    let mut inventory_text = String::new();
    for path in &complete {
        inventory_text.push_str(path);
        inventory_text.push('\n');
    }
    fs::write(tmp.path().join("@artifacts.txt"), inventory_text)?;
    check()?;
    fs::rename(tmp.path(), root.join(&s.id))?;
    s.resources = resources;
    if let Some(row) = s.steps.iter_mut().find(|s| s.name == "pack") {
        row.artifacts.extend(names);
    } else {
        let mut row = StepSummary::new("pack", StepStatus::Pass);
        row.artifacts = names.into_iter().collect();
        s.steps.push(row);
        s.total_steps = Some(s.steps.len() as u32);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_of_test_files_has_no_empty_part() {
        let root = crate::unit::REPOSITORY;
        assert_eq!(directory(root, ""), ".");
        assert_eq!(directory(root, "tests/data"), "tests/data");
        assert_eq!(directory("demo", ""), "units/demo");
        assert_eq!(directory("demo", "tests"), "units/demo/tests");
        assert_eq!(directory_in("libs/recipe", ""), "libs/recipe");
        assert_eq!(directory_in("libs/recipe", "tests"), "libs/recipe/tests");
    }

    #[test]
    fn a_text_is_found_also_where_two_parts_of_the_file_meet() {
        let text = [b'a'; 40];
        for before in [0, 7, (1 << 20) - 40, (1 << 20) - 20, 1 << 20] {
            let mut file = vec![0; before];
            file.extend(&text[1..]);
            assert!(!holds(&file[..], &text).unwrap(), "{before}");
            file.push(b'a');
            assert!(holds(&file[..], &text).unwrap(), "{before}");
            file.extend([0; 50]);
            assert!(holds(&file[..], &text).unwrap(), "{before}");
        }
        assert!(!holds(&b""[..], &text).unwrap());
    }
}
