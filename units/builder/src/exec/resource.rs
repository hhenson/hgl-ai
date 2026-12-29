//! Build optional recipe resources during packing. Give the producer only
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
mod store;

pub(crate) fn prepare(
    lane: &Lane,
    job: &Prepared,
    pack: &Path,
    cancel: &Cancel,
) -> Vec<ResourceRow> {
    let platform = lane.exec.platform();
    let mut rows = Vec::new();
    for r in &job.recipe.resources {
        if !r.platforms.contains(&platform) {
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
        let files = snapshot(Path::new(&job.ws.src), &src, &list, self.cancel)?;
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
            "resource.v1",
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
        let limit = job.opts.artifact_limit.get();
        let copy = base.join("artifact.tar");
        let (made, digest) = store::obtain(
            &lane.cfg.root.join("resource-store"),
            key,
            &copy,
            limit,
            self.cancel,
            |tar| {
                let build = base.join("build");
                let tmp = base.join("scratch");
                fs::create_dir(&build)?;
                fs::create_dir(&tmp)?;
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
                let mut launch = launcher.start("step", &[&build, &tmp], &reads)?;
                launch.step_temp(&base)?;
                launch.admitted(reservation.as_ref().map(|v| v.0.registration()));
                let env = environment(&job.recipe, &sdks, &src, &build, &tmp);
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
                archive::pack(&build, &r.output, tar, limit)?;
                check_sdks()
            },
        )?;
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
