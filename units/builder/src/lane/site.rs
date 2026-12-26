//! Operations at the execution site, including transfers across the SSH boundary.
use super::*;
use std::os::fd::OwnedFd;
use std::process::{Command, Stdio};

/// What a step can leave in its Cargo home that every later build of the checkout would use
/// and no diff shows (hgl-ai#3563): settings, programs and unpacked sources. Cargo checks
/// a `.crate` against the lock only when it unpacks it, so it unpacks each again.
const CARGO_LEFT: [&str; 4] = ["config.toml", "config", "bin", "registry/src"];

/// Select the checkout's reusable build directory after tree has granted ownership
/// and the executor has settled former commands. Tree seeds some checkouts by
/// copying `build/`, so keep the generation record beside it.
fn warm_build(dir: &Path, generation: u64) -> Result<(crate::build::SlotUse, Option<String>)> {
    use crate::build::SlotUse;
    use std::io::ErrorKind::NotFound;

    let record = dir.join("build-generation");
    let previous = match fs::read_to_string(&record) {
        Ok(value) => value.trim().parse::<u64>().ok(),
        Err(e) if matches!(e.kind(), NotFound | std::io::ErrorKind::InvalidData) => None,
        Err(e) => return Err(e).context("reading the build slot's roots generation"),
    };
    let build = dir.join("build");
    if previous == Some(generation) && build.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Ok((SlotUse::Warm, None));
    }

    let reason = match previous {
        Some(old) if old != generation => {
            format!("builder roots changed from generation {old} to {generation}")
        }
        Some(_) => "the build slot's output directory is missing or unusable".into(),
        None => format!("the build slot has no recorded roots generation (current: {generation})"),
    };
    let parent = crate::cache::at::open_pinned(dir)?;
    remove_left(&parent, "build").context("clearing the build slot")?;
    fs::create_dir(&build)?;
    // Publish only after the old outputs are gone. An interrupted reset with
    // a stale record will start cold again.
    let mut stamp = tempfile::NamedTempFile::new_in(dir)?;
    writeln!(stamp, "{generation}")?;
    stamp
        .persist(&record)
        .context("recording the build slot's roots generation")?;
    Ok((SlotUse::Cold, Some(reason)))
}

/// Make the Cargo home `home` without [`CARGO_LEFT`]. No link that a step left there is
/// followed: one in place of a directory is removed. Where a step took the rights to change
/// a directory of it, the whole home goes. `home`'s parent is not a step's.
fn renew_cargo_home(home: &Path) -> std::io::Result<()> {
    let (parent, name) = home
        .parent()
        .zip(home.file_name().and_then(|name| name.to_str()))
        .ok_or_else(|| std::io::Error::other("no Cargo home"))?;
    let parent = crate::cache::at::open_pinned(parent)?;
    let kept = match clear_cargo_home(&parent, name) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            remove_left(&parent, name)?;
            false
        }
        kept => kept?,
    };
    if kept { Ok(()) } else { fs::create_dir(home) }
}

fn remove_left(dir: &OwnedFd, name: &str) -> std::io::Result<()> {
    match crate::cache::remove_at_detailed(dir, &std::ffi::CString::new(name)?) {
        Err(e) if e.errno != rustix::io::Errno::NOENT => Err(e.errno.into()),
        _ => Ok(()),
    }
}

/// The directory `name` of `dir`, if it is one. Anything else of that name is removed.
fn open_left(dir: &OwnedFd, name: &str) -> std::io::Result<Option<OwnedFd>> {
    use rustix::fs::{Mode, OFlags, openat};
    use rustix::io::Errno;
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(dir, name, flags, Mode::empty()) {
        Ok(found) => Ok(Some(found)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => remove_left(dir, name).map(|()| None),
        Err(e) => Err(e.into()),
    }
}

/// Whether there is a Cargo home `name` in `parent`, now without [`CARGO_LEFT`].
fn clear_cargo_home(parent: &OwnedFd, name: &str) -> std::io::Result<bool> {
    let Some(home) = open_left(parent, name)? else {
        return Ok(false);
    };
    for left in CARGO_LEFT {
        match left.split_once('/') {
            None => remove_left(&home, left)?,
            Some((below, left)) => {
                if let Some(below) = open_left(&home, below)? {
                    remove_left(&below, left)?;
                }
            }
        }
    }
    Ok(true)
}

impl Lane {
    pub(super) fn select_build_slot(
        &self,
        dir: &str,
        id: &str,
        cold: bool,
    ) -> Result<(String, crate::build::SlotUse, Option<String>)> {
        use crate::build::SlotUse;
        if cold {
            return Ok((format!("{dir}/build/{id}"), SlotUse::Cold, None));
        }
        let (slot, reason) = match self.exec.roots_generation() {
            Some(n) => warm_build(Path::new(dir), n)?,
            None => (SlotUse::Warm, None),
        };
        Ok((format!("{dir}/build"), slot, reason))
    }

    pub(super) async fn check_site(&mut self) -> Result<()> {
        let processors = if let Some(ssh) = self.ssh.clone() {
            let mut reachable = ssh.conn().watch();
            reachable.wait_for(|up| *up).await?;
            let remote = self
                .cfg
                .remote
                .as_ref()
                .context("remote configuration missing")?;
            let tree = remote.tree.clone().context("missing remote tree")?;
            let checks = self.checks()?.to_owned();
            tokio::task::spawn_blocking(move || {
                ssh.check_commands(&tree, &checks)?;
                ssh.processors().map_err(|e| anyhow::anyhow!("{e:?}"))
            })
            .await??
        } else {
            std::thread::available_parallelism()?.get()
        };
        self.accept_processors(processors)
    }

    fn accept_processors(&mut self, processors: usize) -> Result<()> {
        if self.admission.is_none() {
            self.serial_jobs
                .get_mut()
                .unwrap()
                .check_processors(processors)
                .map_err(anyhow::Error::msg)?;
        }
        self.site_processors = Some(processors);
        Ok(())
    }

    pub(crate) fn available(&self) -> bool {
        self.ssh.as_ref().is_none_or(|s| *s.conn().watch().borrow())
    }

    /// Its `changed` returns when a remote executor is lost or back.
    pub(crate) fn connection_changes(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        self.ssh.as_ref().map(|s| s.conn().watch())
    }

    pub(super) fn checks(&self) -> Result<&str> {
        match &self.cfg.remote {
            Some(remote) => remote.checks.as_deref().context("missing remote checks"),
            None => self.cfg.checks.to_str().context("checks path"),
        }
    }

    pub(super) fn logs(&self, ws: &Workspace, id: &str, task: bool) -> Result<PathBuf> {
        if task && self.ssh.is_none() {
            Ok(Path::new(&ws.src)
                .parent()
                .context("no place")?
                .join("logs")
                .join(id))
        } else {
            Ok(self.cfg.root.join("logs").join(id))
        }
    }

    pub(crate) fn forget_log(&self, id: &str) -> Result<()> {
        crate::build::check_build_id(id)?;
        let index = self.cfg.root.join("log-index").join(id);
        if index.exists() {
            fs::remove_file(index)?;
        }
        let path = self.cfg.root.join("logs").join(id);
        if self.ssh.is_some() && path.exists() {
            fs::remove_dir_all(path)?;
        }
        Ok(())
    }

    pub(crate) fn inputs<'a>(
        &self,
        ws: &Workspace,
        root: &Path,
        builds: impl IntoIterator<Item = &'a str>,
    ) -> Result<String> {
        if let Some(ssh) = &self.ssh {
            let dest = format!("{}/artifacts", ws.tmp);
            for id in builds {
                let path = if id.is_empty() {
                    dest.clone()
                } else {
                    format!("{dest}/{id}")
                };
                ssh.upload_tree(&root.join(id), &path)
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            }
            Ok(dest)
        } else {
            Ok(root.display().to_string())
        }
    }

    pub(super) fn prepare_tree(&self, build: &str, tmp: &str) -> Result<()> {
        if let Some(ssh) = &self.ssh {
            ssh.prepare_tree(build, tmp)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        } else {
            fs::create_dir_all(tmp)?;
            fs::create_dir_all(build)?;
        }

        Ok(())
    }

    /// The Cargo home of the steps in this checkout, in its own build directory. cap
    /// grants no step the account's registry, and a home that two branches write
    /// would carry one's sources into the other's build. A macOS step has the home
    /// that its dependency fetch links. What an earlier build left there of
    /// [`CARGO_LEFT`] is removed first.
    pub(super) fn cargo_home(&self, ws: &Workspace) -> Result<Option<CargoPaths>> {
        if self.exec.platform() != Platform::Linux {
            return Ok(None);
        }
        let home = format!("{}/cargo-home", ws.build);
        // cap opens each directory that it grants.
        self.prepare_tree(&ws.build, &ws.tmp)?;
        match &self.ssh {
            Some(ssh) => ssh
                .renew_cargo_home(&home, &CARGO_LEFT)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?,
            None => renew_cargo_home(Path::new(&home))
                .with_context(|| format!("clearing the Cargo home {home}"))?,
        }
        Ok(Some(CargoPaths::Task { home: home.into() }))
    }

    pub(super) fn checkout_dir(&self, result: &Value) -> Result<String> {
        let reported = field(result, "dir")?;
        if let Some(remote) = &self.cfg.remote {
            let dir = reported.replace('\\', "/");
            ensure!(
                !dir.split('/').any(|p| p == ".."),
                "invalid remote directory"
            );
            if dir.starts_with('/') || dir.as_bytes().get(1) == Some(&b':') {
                return Ok(dir);
            }
            return Ok(format!("{}/{}", remote.root.trim_end_matches('/'), dir));
        }
        let path = Path::new(reported);
        ensure!(path.is_absolute() || clean(path), "invalid tree directory");
        Ok(self
            .cfg
            .root
            .join(path)
            .canonicalize()?
            .to_str()
            .context("invalid tree path")?
            .into())
    }

    pub(super) fn tree_command(
        &self,
        cmd: &str,
        args: &[&str],
        input: Option<Value>,
    ) -> Result<(Option<i32>, Value)> {
        if let Some(ssh) = &self.ssh {
            let remote = self
                .cfg
                .remote
                .as_ref()
                .context("remote configuration missing")?;
            let out = ssh
                .unit_command(
                    "tree",
                    remote.tree.as_deref().context("missing tree path")?,
                    cmd,
                    args,
                    input.as_ref(),
                )
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            return Ok((
                out.code,
                serde_json::from_str(&out.stdout).context("unreadable remote tree reply")?,
            ));
        }
        let mut c = Command::new(&self.cfg.tree);
        c.arg(cmd).args(args).arg("--json");
        let request = input
            .map(|v| -> Result<_> {
                let mut file = tempfile::NamedTempFile::new_in(&self.cfg.root)?;
                file.write_all(&serde_json::to_vec(&v)?)?;
                c.arg("--request").arg(file.path());
                Ok(file)
            })
            .transpose()?;
        let out = c.stdin(Stdio::null()).output()?;
        drop(request);
        let result: Value = serde_json::from_slice(&out.stdout).context("unreadable tree reply")?;
        Ok((out.status.code(), result))
    }

    /// `checks change`, by the program `checks`, on the trees of `request`: its exit and its result. The
    /// request is a file on the execution site, since a large change has no room in a
    /// remote command line.
    pub(super) fn checks_change(
        &self,
        ws: &Workspace,
        checks: &str,
        request: &Value,
    ) -> Result<(Option<i32>, Value)> {
        const FILE: &str = "change.json";
        let staged = tempfile::tempdir_in(&self.cfg.root)?;
        let file = staged.path().join(FILE);
        fs::write(&file, serde_json::to_vec(request)?)?;
        let (code, stdout) = if let Some(ssh) = &self.ssh {
            let dir = format!("{}/change-{}", ws.tmp, crate::build::new_build_id());
            let args = ["--request", &format!("{dir}/{FILE}")];
            let out = ssh
                .upload_tree(staged.path(), &dir)
                .and_then(|()| ssh.unit_command("checks", checks, "change", &args, None))
                .map_err(|e| anyhow::anyhow!("checks change: {e:?}"))?;
            ssh.remove(&dir)
                .map_err(|e| anyhow::anyhow!("checks change: {e:?}"))?;
            (out.code, out.stdout.into_bytes())
        } else {
            let mut command = Command::new(checks);
            command.args(["change", "--json", "--request"]).arg(&file);
            let out = command.stdin(Stdio::null()).output()?;
            (out.status.code(), out.stdout)
        };
        // Without a result it can judge nothing, whatever its exit.
        Ok((code, serde_json::from_slice(&stdout).unwrap_or(Value::Null)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    #[test]
    fn a_warm_build_slot_only_keeps_outputs_from_the_current_generation() {
        use crate::build::SlotUse;

        let place = tempfile::tempdir().unwrap();
        let dir = place.path().canonicalize().unwrap();
        let output = dir.join("build/configured");
        fs::create_dir(dir.join("build")).unwrap();
        fs::write(&output, "legacy").unwrap();
        let (slot, reason) = warm_build(&dir, 1).unwrap();
        assert_eq!(slot, SlotUse::Cold);
        assert!(reason.unwrap().contains("no recorded roots generation"));
        assert!(!output.exists());

        fs::write(&output, "generation one").unwrap();
        assert_eq!(warm_build(&dir, 1).unwrap(), (SlotUse::Warm, None));
        assert_eq!(fs::read_to_string(&output).unwrap(), "generation one");

        let (slot, reason) = warm_build(&dir, 2).unwrap();
        assert_eq!(slot, SlotUse::Cold);
        assert_eq!(
            reason.as_deref(),
            Some("builder roots changed from generation 1 to 2")
        );
        assert!(!output.exists());
        fs::write(&output, "generation two").unwrap();
        assert_eq!(warm_build(&dir, 2).unwrap(), (SlotUse::Warm, None));
        assert_eq!(fs::read_to_string(&output).unwrap(), "generation two");
    }

    async fn serial_lane(root: &Path) -> Lane {
        let cfg = json!({"host":"build-a","root":root,"tree":"unused","checks":"unused",
            "toolchain":"example","resources":{"concurrency":0}});
        Lane::new(serde_json::from_value(cfg).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_serial_lane_checks_its_startup_settings_before_caching_the_site_count() {
        let root = tempfile::tempdir().unwrap();
        let mut lane = serial_lane(root.path()).await;
        assert!(lane.processors().is_ok());
        lane.site_processors = None;
        let rules = lane.serial_jobs.get_mut().unwrap();
        rules.configured_jobs = true;
        rules.jobs = 5;
        let why = lane.accept_processors(4).unwrap_err().to_string();
        assert!(why.contains("4 processors"), "{why}");
        assert!(lane.processors().is_err());
        lane.accept_processors(8).unwrap();
        assert_eq!(lane.processors().unwrap(), 8);
    }

    #[tokio::test(start_paused = true)]
    async fn placement_accepts_a_recipe_for_a_larger_execution_host() {
        let root = tempfile::tempdir().unwrap();
        let mut lane = serial_lane(root.path()).await;
        lane.accept_processors(2).unwrap();
        let rev = "a".repeat(40);
        let text = "repo='demo'\nunit='build'\n[[step]]\nname='test'\nrun='test'\njobs=8";
        let recipe = lane
            .placement_recipe("", "demo", "build", &rev, true, text)
            .unwrap();
        let installed = lane.cfg.installed_recipes("demo").join("build");
        assert_eq!(fs::read_to_string(installed).unwrap(), text);
        assert_eq!(
            fs::read_to_string(root.path().join("placement").join(rev).join("build")).unwrap(),
            text
        );
        assert!(
            lane.check_jobs(&recipe)
                .unwrap_err()
                .to_string()
                .contains("2 processors")
        );
    }

    #[test]
    fn a_cargo_home_keeps_its_downloads_and_nothing_that_changes_a_build() {
        let place = tempfile::tempdir().unwrap();
        let home = place.path().join("cargo-home");
        renew_cargo_home(&home).unwrap();
        assert!(home.is_dir());
        let put = |path: &str| {
            let path = home.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "left").unwrap();
        };
        let kept = ["registry/cache/index/a.crate", "registry/index/a", "git/a"];
        for path in kept {
            put(path);
        }
        for path in [
            "config.toml",
            "config",
            "bin/cargo",
            "registry/src/a/lib.rs",
        ] {
            put(path);
        }
        renew_cargo_home(&home).unwrap();
        for left in CARGO_LEFT {
            assert!(home.join(left).symlink_metadata().is_err(), "{left}");
        }
        assert!(kept.iter().all(|path| home.join(path).is_file()));
        // A step can take the rights to change its home. That must not end each later build.
        put("config.toml");
        fs::set_permissions(&home, fs::Permissions::from_mode(0o555)).unwrap();
        renew_cargo_home(&home).unwrap();
        assert!(home.is_dir() && !home.join("config.toml").exists());
    }

    #[test]
    fn a_link_in_a_cargo_home_goes_and_what_it_names_stays() {
        let place = tempfile::tempdir().unwrap();
        let home = place.path().join("cargo-home");
        let other = place.path().join("other");
        for dir in ["src", "bin", "registry/src"] {
            fs::create_dir_all(other.join(dir)).unwrap();
            fs::write(other.join(dir).join("own"), "").unwrap();
        }
        fs::write(other.join("config.toml"), "").unwrap();
        let whole = || {
            let own = ["src/own", "bin/own", "registry/src/own", "config.toml"];
            own.iter().all(|path| other.join(path).is_file())
        };
        // The home itself.
        symlink(&other, &home).unwrap();
        renew_cargo_home(&home).unwrap();
        assert!(home.symlink_metadata().unwrap().is_dir() && whole());
        // An entry, and a directory above one.
        symlink(&other, home.join("registry")).unwrap();
        symlink(other.join("bin"), home.join("bin")).unwrap();
        symlink(other.join("config.toml"), home.join("config.toml")).unwrap();
        renew_cargo_home(&home).unwrap();
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
        fs::create_dir(home.join("registry")).unwrap();
        symlink(other.join("src"), home.join("registry/src")).unwrap();
        renew_cargo_home(&home).unwrap();
        assert_eq!(fs::read_dir(home.join("registry")).unwrap().count(), 0);
        assert!(whole());
    }
}
