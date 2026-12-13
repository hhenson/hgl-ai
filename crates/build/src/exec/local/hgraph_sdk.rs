//! Native builder SDK preparation. Only the tag crosses from the job checkout.
//! Stage the exact release via the checkout transport and run its installer
//! with a private writable directory on the SDK volume.
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{Local, MacStepMode};
use crate::Recipe;
use crate::driver::Options;
use crate::exec::{Cancel, Executor, StepSpec, Workspace};
use crate::lock::FileLock;
use hgl_ai_proto::build::Platform;

const SCRIPT: &str = "scripts/provision-hgraph-sdk.sh";
const LOG: &str = "provision-hgraph-sdk.log";

fn release(tag: &str) -> bool {
    tag.len() <= 64
        && tag.split('.').count() == 3
        && tag
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn read_file(path: &Path, limit: u64) -> io::Result<String> {
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(io::Error::other("expected a small regular file"));
    }
    let mut text = String::new();
    file.take(limit).read_to_string(&mut text)?;
    Ok(text)
}

fn complete(dir: &Path, tag: &str) -> bool {
    dir.symlink_metadata().is_ok_and(|m| m.is_dir())
        && read_file(&dir.join("hgl-sdk.txt"), 4096).is_ok_and(|stamp| {
            stamp
                .lines()
                .any(|line| line.strip_prefix("tag=") == Some(tag))
        })
}

pub(super) fn installed(root: &Path) -> Option<BTreeSet<String>> {
    let entries = match root.read_dir() {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(BTreeSet::new()),
        Err(_) => return None,
    };
    let mut tags = BTreeSet::new();
    for entry in entries {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if let Some(tag) = name.to_str().and_then(|s| s.strip_prefix("hgraph-sdk-"))
            && release(tag)
            && complete(&entry.path(), tag)
        {
            tags.insert(tag.to_owned());
        }
    }
    Some(tags)
}

// A killed build or a script that fails after stamping cannot expose an SDK.
fn install(
    root: &Path,
    tag: &str,
    build: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let name = format!("hgraph-sdk-{tag}");
    let dest = root.join(&name);
    if complete(&dest, tag) {
        return Ok(());
    }
    let _lock = FileLock::lock(&root.join(format!(".{name}.lock")))
        .map_err(|e| format!("locking {name}: {e}"))?;
    if complete(&dest, tag) {
        return Ok(());
    }
    let stage = tempfile::Builder::new()
        .prefix(".provision-")
        .tempdir_in(root)
        .map_err(|e| format!("staging {name}: {e}"))?;
    build(stage.path())?;
    let sdk = stage.path().join("sdk");
    if !complete(&sdk, tag) {
        return Err(format!("{name}: missing or incorrect hgl-sdk.txt"));
    }
    // Preserve nonempty pre-existing directories the installer would refuse.
    fs::rename(sdk, dest).map_err(|e| format!("publishing {name}: {e}"))
}

fn git(local: &Local, cwd: &str, args: &[&str]) -> Result<String, String> {
    match local.git(cwd, args) {
        Ok(out) if out.ok => Ok(out.stdout),
        _ => {
            let action = args
                .iter()
                .find(|arg| !arg.starts_with('-'))
                .copied()
                .unwrap_or("command");
            Err(format!("git {action} failed preparing the SDK inputs"))
        }
    }
}

struct Provision<'a> {
    local: &'a Local,
    ws: &'a Workspace,
    recipe: &'a Recipe,
    opts: &'a Options,
    compiler: Option<&'a str>,
    cancel: &'a Cancel,
}

pub(super) fn ensure(
    local: &Local,
    ws: &Workspace,
    recipe: &Recipe,
    opts: &Options,
    compiler: Option<&str>,
    cancel: &Cancel,
) -> Result<(), String> {
    let (Some(root), Some(deps)) = (local.sdk("hgraph-sdks"), local.sdk("hgraph-deps")) else {
        // Leave missing keys to the ordinary per-step needs check and rerouting.
        return Ok(());
    };
    let text = if let Some(mirror) = compiler {
        git(local, mirror, &["show", "HEAD:HGRAPH_TAG"])?
    } else {
        read_file(&Path::new(&ws.src).join("HGRAPH_TAG"), 67)
            .map_err(|e| format!("reading HGRAPH_TAG: {e}"))?
    };
    let tag = text.trim_end_matches('\n');
    if !release(tag) {
        return Err("expected a numeric release in HGRAPH_TAG".into());
    }
    let job = Provision {
        local,
        ws,
        recipe,
        opts,
        compiler,
        cancel,
    };
    install(Path::new(&root), tag, |stage| {
        if cancel.is_cancelled() {
            return Err("stopped".into());
        }
        let scratch = tempfile::tempdir_in(&ws.tmp).map_err(|e| e.to_string())?;
        let src = scratch.path().canonicalize().map_err(|e| e.to_string())?;
        let script = job.inputs(&src, tag).map_err(|e| format!("{tag}: {e}"))?;
        job.run(stage, &src, &script, tag, &deps)
    })
}

impl Provision<'_> {
    fn inputs(&self, src: &Path, tag: &str) -> Result<PathBuf, String> {
        let source = src.join("release");
        fs::create_dir(&source).map_err(|e| e.to_string())?;
        let cwd = &source.to_string_lossy();
        let url = self
            .opts
            .git_urls
            .get(self.recipe.hgraph_repo().ok_or("missing HGL_HGRAPH_REPO")?)
            .ok_or("missing release repository clone URL")?;
        let reference = format!("refs/tags/{tag}");
        git(self.local, cwd, &["init", "--quiet", "--template="])?;
        git(
            self.local,
            cwd,
            &[
                "fetch",
                "--quiet",
                "--depth=1",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--",
                url,
                &format!("{reference}:{reference}"),
            ],
        )?;
        git(
            self.local,
            cwd,
            &["checkout", "--quiet", "--detach", &reference],
        )?;
        let script = source.join(SCRIPT);
        if script.try_exists().map_err(|e| e.to_string())? {
            return Ok(script);
        }

        // Through 0.9.35 the installer and its siblings live in the compiler.
        // Use the recipe pin, never scripts from a PR requesting a new SDK.
        let mirror = match self.compiler {
            Some(mirror) => mirror.to_owned(),
            None => {
                let dep = self
                    .recipe
                    .git_dependencies
                    .iter()
                    .find(|d| d.name == "compiler")
                    .ok_or("no pinned compiler for SDK provisioning")?;
                let url = self
                    .opts
                    .git_urls
                    .get(&dep.repo)
                    .ok_or("missing compiler clone URL")?;
                self.local
                    .stage_git(self.ws, dep, url)
                    .map_err(|_| "fetching the pinned installer")?
            }
        };
        git(
            self.local,
            &mirror,
            &[
                &format!("--work-tree={}", src.display()),
                "checkout",
                "HEAD",
                "--",
                "scripts",
            ],
        )?;
        Ok(src.join(SCRIPT))
    }

    fn date_source(&self, profiled: bool) -> Result<PathBuf, String> {
        let date = self
            .recipe
            .sources
            .iter()
            .find(|s| s.name == "date")
            .ok_or("no date source pin")?;
        let sources = std::slice::from_ref(date);
        let logs = &self.opts.log_dir;
        let local = self.local;
        let staged = if profiled {
            local.profiled_sources(&local.fetch_layout()?, sources, logs, self.cancel)?
        } else {
            local.plain_sources(self.ws, sources, logs, self.cancel)?
        };
        let (_, date) = staged.first().ok_or("date source was not staged")?;
        // The installer checks the version. Keep the archive pin in the recipe.
        let mut entries = fs::read_dir(date).map_err(|e| e.to_string())?;
        match (entries.next(), entries.next()) {
            (Some(Ok(dir)), None) if dir.file_type().is_ok_and(|t| t.is_dir()) => Ok(dir.path()),
            _ => Err("expected one top-level directory in the date archive".into()),
        }
    }

    fn run(
        &self,
        stage: &Path,
        src: &Path,
        script: &Path,
        tag: &str,
        deps: &str,
    ) -> Result<(), String> {
        let local = self.local;
        let profiled = local.platform == Platform::Macos
            && local.mac_mode(self.ws).map_err(|e| e.to_string())? == MacStepMode::MultiUser;
        let date = self.date_source(profiled)?;
        let work = stage
            .canonicalize()
            .map_err(|e| e.to_string())?
            .display()
            .to_string();
        let isolated = Workspace {
            src: work.clone(),
            build: work.clone(),
            tmp: work.clone(),
            job: Some(work.clone()),
            clone: Some(src.display().to_string()),
            base_sha: None,
            slot: false,
        };
        let mut env = vec![
            (
                "HGL_HGRAPH_SOURCE".into(),
                src.join("release").display().to_string(),
            ),
            ("HGL_HGRAPH_DATE_SOURCE".into(), date.display().to_string()),
            ("HGL_HGRAPH_DEPS".into(), deps.to_owned()),
            ("HGL_BUILD_JOBS".into(), "4".into()),
            ("INSTALLER".into(), script.display().to_string()),
            ("SDK_TAG".into(), tag.into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ];
        if local.platform == Platform::Linux {
            env.push(("CXX".into(), "g++-15".into()));
            env.push(("LD_LIBRARY_PATH".into(), format!("{deps}/lib")));
        } else {
            env.push(("CXX".into(), "clang++".into()));
            env.push(("MACOSX_DEPLOYMENT_TARGET".into(), "26.0".into()));
        }
        let step = StepSpec {
            name: "provision-hgraph-sdk".into(),
            cwd: ".".into(),
            scratch: Some(work.clone()),
            script: r#"exec /bin/bash "$INSTALLER" "$SDK_TAG" "$PWD/sdk""#.into(),
            env,
            cargo: None,
            limit_slice: false,
            address_limit: true,
            macos_debug: false,
            mem_bytes: 32 << 30,
            time: Duration::from_secs(3600),
        };
        let log = self.opts.log_dir.join(LOG);
        let cap = hgl_ai_cap::CapSpec::new(step.mem_bytes).with_time(step.time);
        let result = if profiled {
            local.profiled_step(&isolated, &step, &log, self.cancel, cap)
        } else {
            // Use env -i on plain hosts too. No checkout transport or recipe environment.
            local.run_step_cmd(
                &isolated,
                &step,
                |nonce| super::inherited_step(&step, stage, Path::new(&work), nonce, None),
                cap,
                &log,
                self.cancel,
            )
        }
        .map_err(|e| format!("starting installer: {e}"))?;
        if result.stopped || self.cancel.is_cancelled() {
            return Err("stopped".into());
        }
        if result.exit != Some(0) || result.limit.is_some() || result.error.is_some() {
            return Err(format!("provisioning {tag} failed (log {LOG})"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(dir: &Path, tag: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("hgl-sdk.txt"), format!("tag={tag}\narrow=off\n")).unwrap();
    }

    #[test]
    fn inventory_only_reports_matching_complete_releases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for tag in ["0.9.35", "0.9.34", "invalid", "1.2.3\nhidden"] {
            stamp(&root.join(format!("hgraph-sdk-{tag}")), tag);
        }
        stamp(&root.join("hgraph-sdk-0.9.33"), "0.9.32");
        fs::create_dir(root.join("hgraph-sdk-0.9.36")).unwrap();
        std::os::unix::fs::symlink(
            root.join("hgraph-sdk-0.9.35"),
            root.join("hgraph-sdk-1.2.3"),
        )
        .unwrap();
        assert_eq!(
            installed(root).unwrap(),
            ["0.9.34".into(), "0.9.35".into()].into()
        );
        for bad in [
            "",
            "../1.2.3",
            "1.2.3/../x",
            "--flag",
            "1.2.3\n4.5.6",
            "1..3",
            "1.2.3;cmd",
        ] {
            assert!(!release(bad));
        }
    }

    #[test]
    fn failed_or_incomplete_builds_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let tag = "0.9.35";
        assert!(
            install(root, tag, |work| {
                stamp(&work.join("sdk"), tag);
                Err("failed after stamping".into())
            })
            .is_err()
        );
        assert!(install(root, tag, |_| Ok(())).is_err());
        assert!(installed(root).unwrap().is_empty());
        install(root, tag, |work| {
            stamp(&work.join("sdk"), tag);
            Ok(())
        })
        .unwrap();
        install(root, tag, |_| panic!("already installed")).unwrap();
    }

    #[test]
    fn concurrent_jobs_install_once_under_the_tag_lock() {
        use std::sync::{
            Barrier,
            atomic::{AtomicUsize, Ordering},
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let calls = AtomicUsize::new(0);
        let start = Barrier::new(2);
        let job = || {
            start.wait();
            install(root, "0.9.35", |work| {
                calls.fetch_add(1, Ordering::SeqCst);
                assert!(
                    FileLock::try_lock(&root.join(".hgraph-sdk-0.9.35.lock"))
                        .unwrap()
                        .is_none()
                );
                stamp(&work.join("sdk"), "0.9.35");
                assert!(installed(root).unwrap().is_empty());
                Ok(())
            })
            .unwrap();
        };
        std::thread::scope(|s| {
            s.spawn(job);
            job();
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(installed(root).unwrap(), ["0.9.35".into()].into());
    }
}
