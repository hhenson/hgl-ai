//! Only the run and report half of the local executor.
use super::{
    ARTIFACT_FILES, ARTIFACT_LIMIT, Cancel, Executor, HostError, StepRun, StepSpec, Workspace,
    expand_vars, launch::Launcher, wildcard,
};
use crate::{build::Platform, cap::CapSpec};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
};
pub struct Local {
    pub launcher: Launcher,
    pub inputs: BTreeMap<PathBuf, [u8; 32]>,
    pub sdk: BTreeMap<String, String>,
}

// Run packed entry points with literal arguments. Some packs first unpack a
// declared tar file and change directory before running several suites.
fn packed_command(script: &str) -> std::io::Result<String> {
    let invalid = || std::io::Error::other("expected a packed test program");
    let words = shlex::split(script).ok_or_else(invalid)?;
    let relative = |s: &str| {
        s.contains('/')
            && Path::new(s).components().all(|c| {
                matches!(
                    c,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            })
    };
    let mut commands = Vec::new();
    let mut program = false;
    for args in words.split(|s| s == "&&") {
        program = match args {
            [cd, path] if cd == "cd" && relative(path) => false,
            [tar, flags, path]
                if tar == "tar"
                    && flags == "-xf"
                    && path.starts_with("artifacts/")
                    && relative(path) =>
            {
                false
            }
            [path, ..] if relative(path) => true,
            _ => return Err(invalid()),
        };
        commands.push(shlex::try_join(args.iter().map(String::as_str)).map_err(|_| invalid())?);
    }
    if !program {
        return Err(invalid());
    }
    Ok(commands.join(" && "))
}
impl Local {
    fn step_roots(&self, ws: &Workspace, step: &StepSpec) -> std::io::Result<Vec<PathBuf>> {
        let mut roots = vec![PathBuf::from(&ws.src), PathBuf::from(&ws.build)];
        if let Some(dir) = &step.scratch {
            roots.push(dir.into())
        }
        Ok(roots)
    }
    fn run_step_cmd(
        &self,
        ws: &Workspace,
        step: &StepSpec,
        cmd: impl FnOnce(&mut super::launch::Launch) -> std::io::Result<Command>,
        spec: CapSpec,
        log: &Path,
        cancel: &Cancel,
    ) -> std::io::Result<StepRun> {
        let roots = self.step_roots(ws, step)?;
        let roots: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
        let mut launch = self.launcher.start("step", &roots)?;
        launch.registration = step.slice.clone();
        let cmd = cmd(&mut launch)?;
        Ok(launch.run(&cmd, spec, log, cancel))
    }
}
fn artifact_directory(ws: &Workspace, dir: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, open, openat};
    let (root, rel) = [&ws.src, &ws.build, &ws.tmp]
        .into_iter()
        .find_map(|root| dir.strip_prefix(root).ok().map(|rel| (root, rel)))
        .ok_or_else(|| std::io::Error::other("outside workspace"))?;
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut fd = open(root.as_str(), flags, Mode::empty())?;
    for part in rel.components() {
        let std::path::Component::Normal(name) = part else {
            return Err(std::io::Error::other("invalid artifact path"));
        };
        fd = openat(&fd, name, flags, Mode::empty())?;
    }
    Ok(fd)
}

pub fn run_capped(cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
    match Launcher::unrecorded().start("step", &[]) {
        Ok(launch) => launch.run(cmd, spec, log, cancel),
        Err(e) => StepRun {
            error: Some(format!("starting the step: {e}")),
            ..StepRun::default()
        },
    }
}

impl Executor for Local {
    fn kind(&self) -> &'static str {
        "local"
    }
    fn platform(&self) -> Platform {
        Platform::current().expect("unsupported platform")
    }
    fn sdk(&self, n: &str) -> Option<String> {
        self.sdk.get(n).cloned()
    }
    fn sdk_names(&self) -> Vec<String> {
        self.sdk.keys().cloned().collect()
    }
    fn has_tool(&self, tool: &str) -> Result<bool, HostError> {
        use std::os::unix::fs::PermissionsExt;
        Ok(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|dir| {
                dir.join(tool)
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            }),
        )
    }
    fn verify_retry(&self) -> bool {
        use sha2::{Digest, Sha256};
        self.inputs.iter().all(|(path, digest)| {
            let mut hash = Sha256::new();
            path.symlink_metadata().is_ok_and(|m| m.is_file())
                && std::fs::File::open(path)
                    .and_then(|mut f| std::io::copy(&mut f, &mut hash))
                    .is_ok()
                && hash.finalize().as_slice() == digest
        })
    }
    fn prepare_step_dirs(&self, ws: &Workspace, indices: &[usize]) -> Result<String, HostError> {
        let create = || -> std::io::Result<String> {
            let root = Path::new(&ws.tmp).canonicalize()?;
            for index in indices {
                let dir = root.join(format!("s{index}"));
                match std::fs::create_dir(&dir) {
                    Ok(()) => {}
                    Err(e)
                        if e.kind() == std::io::ErrorKind::AlreadyExists
                            && dir.symlink_metadata()?.is_dir() => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(root.display().to_string())
        };
        create().map_err(|e| HostError::Failed(e.to_string()))
    }

    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        let spec = CapSpec::new(step.mem_bytes)
            .with_time(step.time)
            .with_address_limit(step.address_limit);
        let mut result = self
            .run_step_cmd(
                ws,
                step,
                |_| {
                    let root = Path::new(&ws.src).canonicalize()?;
                    let cwd = root.join(&step.cwd).canonicalize()?;
                    if !cwd.starts_with(root) {
                        return Err(std::io::Error::other("invalid working directory"));
                    }
                    let mut env = BTreeMap::from([(
                        "PATH".to_owned(),
                        std::env::var("PATH").unwrap_or_default(),
                    )]);
                    env.extend(step.env.iter().cloned());
                    let mut cmd = Command::new("/usr/bin/env");
                    cmd.current_dir(cwd).arg("-i");
                    for (k, v) in env {
                        if k.starts_with('-') || k.contains('=') || k.is_empty() {
                            return Err(std::io::Error::other("invalid test variable"));
                        }
                        cmd.arg(format!("{k}={v}"));
                    }
                    cmd.args(["/bin/sh", "-c", &packed_command(&step.script)?]);
                    Ok(cmd)
                },
                spec,
                log,
                cancel,
            )
            .unwrap_or_else(|e| StepRun {
                error: Some(e.to_string()),
                ..Default::default()
            });
        if matches!(result.exit, Some(126 | 127)) {
            result.launched = None;
            result.error = Some("packed program could not start".into());
        }
        result
    }
    fn collect(
        &self,
        ws: &Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        target: super::ArtifactTarget<'_>,
        cancel: &Cancel,
    ) -> Vec<PathBuf> {
        use std::os::unix::fs::MetadataExt;
        let dest = target.dir;
        let base = Path::new(&ws.src).join(cwd);
        let mut out = Vec::new();
        let mut total = 0u64;
        for p in patterns {
            let p = expand_vars(p, env);
            let full = if Path::new(&p).is_absolute() {
                PathBuf::from(&p)
            } else {
                base.join(&p)
            };
            let (dir, pat) = match (full.parent(), full.file_name()) {
                (Some(d), Some(f)) => (d.to_path_buf(), f.to_string_lossy().into_owned()),
                _ => continue,
            };
            let Ok(directory) = artifact_directory(ws, &dir) else {
                continue;
            };
            let Ok(entries) = rustix::fs::Dir::read_from(&directory) else {
                continue;
            };
            let mut names: Vec<_> = entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_str().ok()?;
                    (name != "." && name != ".." && wildcard(&pat, name)).then(|| name.to_owned())
                })
                .collect();
            names.sort();
            for n in names {
                if cancel.is_cancelled() {
                    return out;
                }
                use rustix::fs::{Mode, OFlags, openat};
                use std::io::Read as _;
                let Ok(fd) = openat(
                    &directory,
                    n.as_str(),
                    OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                ) else {
                    continue;
                };
                let file = std::fs::File::from(fd);
                let Ok(meta) = file.metadata() else { continue };
                let version = format!(
                    "{}:{}:{}:{}:{}",
                    meta.dev(),
                    meta.ino(),
                    meta.len(),
                    meta.mtime(),
                    meta.mtime_nsec()
                );
                if !target.seen.insert((dir.join(&n), version)) {
                    continue;
                }
                let budget = ARTIFACT_LIMIT - total;
                // The copy limit must not truncate the first attempt's inventory.
                if out.len() >= ARTIFACT_FILES || !meta.is_file() || meta.len() > budget {
                    continue;
                }
                if std::fs::create_dir_all(dest).is_err() {
                    continue;
                }
                // Publish only a complete regular file. Replacing a destination name
                // atomically also avoids following a pre-existing destination symlink.
                let Ok(mut tmp) = tempfile::NamedTempFile::new_in(dest) else {
                    continue;
                };
                let Ok(bytes) = std::io::copy(&mut file.take(budget + 1), &mut tmp) else {
                    continue;
                };
                let to = dest.join(&n);
                use std::os::unix::fs::PermissionsExt;
                let permissions =
                    std::fs::Permissions::from_mode(meta.permissions().mode() & 0o777);
                if bytes <= budget
                    && tmp.as_file().set_permissions(permissions).is_ok()
                    && tmp.persist(&to).is_ok()
                {
                    total += bytes;
                    out.push(to);
                }
            }
        }
        out
    }
}

#[test]
fn only_packed_programs_are_test_commands() {
    assert!(packed_command("cargo test").is_err());
    assert!(packed_command("tests/check && cargo build").is_err());
    assert!(packed_command("../other/test").is_err());
    assert!(packed_command("tests/check 'one two' --format=json").is_ok());
    assert!(
        packed_command("tar -xf artifacts/build/test.tar && cd units/demo && tests/check").is_ok()
    );
}
