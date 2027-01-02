//! Build optional resources before consuming steps or at pack time. Give the producer only
//! the files hashed below, never the job checkout, its outputs or the store.
use super::{Cancel, ResourceSdks, ResourceWait};
use crate::{
    build::{ResourceResult, ResourceRow},
    lane::{Lane, Prepared},
    recipe::{self, Resource},
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    process::Command,
};

mod archive;

/// Write the tar `dest` of the directory `dir` below `root`. It has directories and regular
/// files alone, and at most `limit` bytes.
pub(crate) fn tar(root: &Path, dir: &str, dest: &Path, limit: u64) -> Result<()> {
    archive::pack(root, dir, dest, limit)
}

#[cfg(test)]
pub(crate) fn untar(tar: &Path, dest: &Path) -> Result<()> {
    archive::unpack(tar, dest)
}

/// The SHA-256 of the file `path`.
pub(crate) fn sha256(path: &Path) -> Result<String> {
    store::digest(path)
}

#[cfg(target_os = "linux")]
pub(super) mod offline;
mod pinned;
pub(crate) mod store;

pub(crate) struct Build<'a> {
    pub lane: &'a Lane,
    pub job: &'a Prepared,
    pub staged: Option<Staged>,
}

pub(crate) struct Staged {
    dir: tempfile::TempDir,
    _writer: crate::lock::FileLock,
    rows: Vec<ResourceRow>,
}

impl Staged {
    pub(crate) fn publish(self, pack: &Path) -> Result<Vec<ResourceRow>> {
        let source = self.dir.path().join("pack/@resource");
        if source.try_exists()? {
            fs::rename(source, pack.join("@resource"))?;
        }
        Ok(self.rows)
    }
}

// Keep the verified tars outside step grants until packing. Only the
// unpacked copies go beside the job's other read-only Git inputs.
impl Build<'_> {
    pub(crate) fn stage(
        &mut self,
        steps: &[&crate::Step],
        opts: &mut crate::driver::Options,
        cancel: &Cancel,
    ) -> Result<()> {
        let (lane, job) = (self.lane, self.job);
        let needs: std::collections::BTreeSet<_> = steps
            .iter()
            .flat_map(|step| step.needs())
            .filter_map(|need| match need {
                recipe::Need::Resource(name, mode) => Some((name, mode)),
                _ => None,
            })
            .collect();
        if needs.is_empty() {
            return Ok(());
        }
        let root = lane.cfg.root.join("artifacts");
        fs::create_dir_all(&root)?;
        // Producers use a sibling of the pack. Keep both under the writer lock.
        let (dir, writer) = crate::pack::stage(&root, &job.meta.id)?;
        let pack = dir.path().join("pack");
        fs::create_dir(&pack)?;
        let rows = prepare(lane, job, &pack, cancel, |r| {
            needs.contains(&(r.name.clone(), r.mode.clone()))
        });
        for row in &rows {
            let pair = (row.name.clone(), row.mode.clone());
            if matches!(row.result, ResourceResult::Missing) {
                continue;
            }
            let relative = format!("@resource/{}/{}", row.name, row.mode);
            let tar = pack.join(format!("{relative}.tar"));
            let target = Path::new(&job.ws.git_dependency_dir()).join(relative);
            archive::unpack(&tar, &target)?;
            opts.resources
                .insert(pair, target.canonicalize()?.display().to_string());
        }
        self.staged = Some(Staged {
            dir,
            _writer: writer,
            rows,
        });
        Ok(())
    }
}

pub(crate) fn finish(
    lane: &Lane,
    job: &Prepared,
    pack: &Path,
    cancel: &Cancel,
    staged: Option<Staged>,
) -> Result<Vec<ResourceRow>> {
    let mut rows = match staged {
        Some(staged) => staged.publish(pack)?,
        None => Vec::new(),
    };
    let rest = prepare(lane, job, pack, cancel, |r| {
        !rows
            .iter()
            .any(|row| row.name == r.name && row.mode == r.mode)
    });
    rows.extend(rest);
    rows.sort_by_key(|row| {
        job.recipe
            .resources
            .iter()
            .position(|r| r.name == row.name && r.mode == row.mode)
    });
    Ok(rows)
}

fn prepare(
    lane: &Lane,
    job: &Prepared,
    pack: &Path,
    cancel: &Cancel,
    selected: impl Fn(&Resource) -> bool,
) -> Vec<ResourceRow> {
    let platform = lane.exec.platform();
    let mut rows = Vec::new();
    for r in &job.recipe.resources {
        if !r.platforms.contains(&platform) || !selected(r) {
            continue;
        }
        let Some(script) = r.run.command(platform) else {
            continue;
        };
        let make = Producer {
            lane,
            job,
            r,
            script,
            cancel,
        };
        let mut key = String::new();
        let result = make.publish(pack, &mut key).unwrap_or_else(|error| {
            tracing::warn!(build=%job.meta.id, resource=%r.name, mode=%r.mode, %error, "resource missing");
            // No usable snapshot. Identify the failed request separately,
            // without ever looking it up or publishing under its key.
            if key.is_empty() {
                let request = ("missing", &job.tree, &job.recipe.repo, platform, &lane.arch,
                    &lane.cfg.toolchain, &job.recipe.env, r);
                key = hex::encode(Sha256::digest(serde_json::to_vec(&request).unwrap()));
            }
            ResourceResult::Missing
        });
        rows.push(ResourceRow {
            name: r.name.clone(),
            mode: r.mode.clone(),
            key,
            result,
        });
    }
    rows
}

// A producer can leave directories without owner write permission.
// Use the same descriptor-based cleanup as a build on every exit.
struct Stage(tempfile::TempDir);

impl Drop for Stage {
    fn drop(&mut self) {
        if let Err(error) = super::local::remove_dir(self.0.path()) {
            tracing::warn!(?error, "could not clear resource workspace");
        }
    }
}

struct Producer<'a> {
    lane: &'a Lane,
    job: &'a Prepared,
    r: &'a Resource,
    script: &'a str,
    cancel: &'a Cancel,
}

impl Producer<'_> {
    fn publish(&self, pack: &Path, key: &mut String) -> Result<ResourceResult> {
        let (lane, job, r) = (self.lane, self.job, self.r);
        let launcher = lane
            .exec
            .unit_launcher()
            .context("no native resource executor")?;
        ensure!(
            launcher.records().is_some(),
            "resource needs a recorded sandbox"
        );
        let stage = Stage(tempfile::tempdir_in(
            pack.parent().context("missing artifact root")?,
        )?);
        let base = stage.0.path().canonicalize()?;
        let src = base.join("src");
        let cwd = crate::unit::dir(job.recipe.unit.as_deref().context("missing unit")?);
        fs::create_dir_all(src.join(&cwd))?;
        let pin = r
            .git
            .as_ref()
            .map(|name| {
                let dep = job
                    .recipe
                    .git_dependencies
                    .iter()
                    .find(|d| &d.name == name)
                    .context("missing git dependency")?;
                ensure!(
                    lane.cfg.git_urls.contains_key(&dep.repo),
                    "no configured clone URL"
                );
                Ok::<_, anyhow::Error>(dep)
            })
            .transpose()?;
        let mut shared = job.landed_resources;
        let files = if r.paths.is_empty() {
            String::new()
        } else {
            let mut args = vec![
                "--no-literal-pathspecs".to_owned(),
                "ls-files".into(),
                "-z".into(),
                "--".into(),
            ];
            args.extend(r.paths.iter().map(|p| format!(":(top,glob){p}")));
            let list = lane.git(
                &job.ws.src,
                &args.iter().map(String::as_str).collect::<Vec<_>>(),
            )?;
            if shared {
                args.splice(
                    1..3,
                    [
                        "diff".into(),
                        "--quiet".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        job.checked_base.clone(),
                    ],
                );
                shared = lane
                    .git(
                        &job.ws.src,
                        &args.iter().map(String::as_str).collect::<Vec<_>>(),
                    )
                    .is_ok();
            }
            snapshot(Path::new(&job.ws.src), &src, &list, self.cancel)?
        };
        let apple = if cfg!(target_os = "macos") {
            Some(crate::cache::apple::find().map_err(anyhow::Error::msg)?)
        } else {
            None
        };
        let sdks = lane.exec.resource_sdks()?;
        let check_sdks = || -> Result<()> {
            ensure!(lane.exec.resource_sdks()? == sdks, "resource SDKs changed");
            Ok(())
        };
        let identity = serde_json::to_vec(&(
            // The immutable commit covers the lock blob and every recursive
            // gitlink. No checkout or dependency fetch on a hit.
            "resource.v3",
            pin.map(|dep| (dep, &lane.cfg.git_urls, &lane.cfg.rust_default)),
            &job.recipe.repo,
            &cwd,
            r,
            lane.exec.platform(),
            &lane.arch,
            &lane.cfg.toolchain,
            &sdks,
            apple.as_ref().map(|t| (&t.root, &t.sdk)),
            &lane.cfg.host,
            &job.recipe.env,
            ["PATH", "LANG", "LC_ALL", "DEVELOPER_DIR"].map(std::env::var_os),
            environment(
                &job.recipe,
                &sdks,
                Path::new("$HGL_AI_SRC"),
                Path::new("$HGL_AI_BUILD_DIR"),
                Path::new("$TMPDIR"),
            ),
            files,
        ))?;
        *key = hex::encode(Sha256::digest(identity));
        let relative = format!("@resource/{}/{}.tar", r.name, r.mode);
        let dest = pack.join(&relative);
        let copy = base.join("artifact.tar");
        let produce = |tar: &Path| -> Result<()> {
            let build = base.join("build");
            let tmp = base.join("scratch");
            fs::create_dir(&build)?;
            fs::create_dir(&tmp)?;
            let pinned = pin.map(|dep| self.fetch_pin(dep, &base)).transpose()?;
            let wait = ResourceWait::unbounded("resource producer", self.cancel);
            let memory = recipe::DEFAULT_MEMCAP_GB << 30;
            let reservation = job
                .opts
                .admission
                .as_ref()
                .map(|a| a.provision(memory, &wait, &mut |_| {}))
                .transpose()
                .map_err(anyhow::Error::msg)?;
            // A lock or admission wait may have spanned an installation.
            check_sdks()?;
            let mut reads = vec![src.as_path()];
            reads.extend(sdks.readable.iter().map(|path| path.as_path()));
            if let Some(tools) = &apple {
                reads.push(&tools.root);
            }
            let mut writable = vec![build.as_path(), tmp.as_path()];
            if let Some(input) = &pinned {
                reads.push(&input.tree);
                reads.extend(input.rust.rustup_home.as_deref());
                reads.extend(input.tools.iter().map(|p| p.as_path()));
                writable.extend(input.cargo.as_deref());
            }
            let mut launch = launcher.start("resource", &writable, &reads)?;
            launch.step_temp(&base)?;
            launch.admitted(reservation.as_ref().map(|v| v.0.registration()));
            let mut env = environment(&job.recipe, &sdks, &src, &build, &tmp);
            if let Some(input) = &pinned {
                input.environment(&mut env);
            }
            let mut command = Command::new("/usr/bin/env");
            super::local::shell_environment(
                &mut command,
                self.script,
                &env,
                &[],
                launch.nonce(),
                apple.as_ref(),
                Vec::new(),
            )?;
            command.current_dir(src.join(&cwd));
            let cap = crate::cap::CapSpec::new(memory)
                .with_time(crate::config::parse_duration(recipe::DEFAULT_TIME).unwrap())
                .with_address_limit(r.mode != "sanitized")
                .with_pooled(reservation.is_some());
            let log = job
                .opts
                .log_dir
                .join(format!("@resource-{}-{}.log", r.name, r.mode));
            let run = launch.run_piped(&command, cap, &log, self.cancel);
            ensure!(
                !run.stopped
                    && !run.unreachable
                    && run.limit.is_none()
                    && run.error.is_none()
                    && run.exit == Some(0)
                    && !self.cancel.is_cancelled(),
                "producer did not complete successfully"
            );
            archive::pack(&build, &r.output, tar, job.opts.artifact_limit.get())?;
            check_sdks()
        };
        let (made, digest) = if shared {
            store::obtain(
                &lane.cfg.root.join("resource-store"),
                key,
                &copy,
                &lane.resource_limit,
                self.cancel,
                produce,
            )?
        } else {
            produce(&copy)?;
            (true, store::digest(&copy)?)
        };
        ensure!(
            copy.metadata()?.len() <= job.opts.artifact_limit.get(),
            "resource exceeds artifact limit"
        );
        if !made {
            check_sdks()?;
        }
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o400))?;
        fs::rename(copy, dest)?;
        let artifact = format!("artifacts/{relative}");
        Ok(if made {
            ResourceResult::Made { artifact, digest }
        } else {
            ResourceResult::Taken { artifact, digest }
        })
    }
}

// Expand recipe variables in the same order for the key and the command.
// The three private roots have stable logical names in the key.
fn environment(
    recipe: &crate::Recipe,
    sdks: &ResourceSdks,
    src: &Path,
    build: &Path,
    tmp: &Path,
) -> Vec<(String, String)> {
    let mut env = vec![
        ("HGL_AI_SRC".into(), src.display().to_string()),
        ("HGL_AI_BUILD_DIR".into(), build.display().to_string()),
        ("TMPDIR".into(), tmp.display().to_string()),
        ("HOME".into(), tmp.display().to_string()),
    ];
    let reserved = env.len();
    env.extend(
        sdks.prefixes
            .iter()
            .map(|(name, path)| (recipe::sdk_var(name), path.clone())),
    );
    for (name, value) in &recipe.env {
        if name != "HGL_AI_RECORD" && !env[..reserved].iter().any(|(k, _)| k == name) {
            let value = recipe::expand_vars(value, &env);
            env.push((name.clone(), value));
        }
    }
    env
}

fn snapshot(root: &Path, src: &Path, list: &str, cancel: &Cancel) -> Result<String> {
    let dir = crate::log::open_dir(root)?;
    ensure!(
        !list.is_empty() && list.ends_with('\0'),
        "missing or incomplete resource inputs"
    );
    let mut hash = Sha256::new();
    for name in list.split_terminator('\0') {
        ensure!(
            !cancel.is_cancelled() && !name.contains('\u{fffd}'),
            "resource snapshot unavailable"
        );
        let path = Path::new(name);
        let mut file = crate::log::open_file(&dir, path)?;
        let m = file.metadata()?;
        ensure!(m.is_file(), "resource input must be a regular file");
        let dest = src.join(path);
        fs::create_dir_all(dest.parent().unwrap())?;
        let mut copy = File::create_new(&dest)?;
        let mode: u32 = if m.mode() & 0o111 != 0 { 0o555 } else { 0o444 };
        copy.set_permissions(fs::Permissions::from_mode(mode))?;
        let size = io::copy(&mut file, &mut copy)?;
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name.as_bytes());
        hash.update(mode.to_be_bytes());
        hash.update(size.to_be_bytes());
        io::copy(&mut File::open(dest)?, &mut hash)?;
    }
    Ok(hex::encode(hash.finalize()))
}

#[cfg(test)]
mod tests;
