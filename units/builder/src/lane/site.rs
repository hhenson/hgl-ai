//! Operations at the execution site, including transfers across the SSH boundary.
use super::*;
use std::os::fd::OwnedFd;
use std::process::Command;

/// What a step can leave in its Cargo home that every later build of the checkout would use
/// and no diff shows (hgl-ai#3563): settings, programs and unpacked sources. Cargo checks
/// a `.crate` against the lock only when it unpacks it, so it unpacks each again.
const CARGO_LEFT: [&str; 4] = ["config.toml", "config", "bin", "registry/src"];

/// Select the reusable build directory after tree has granted ownership and the
/// executor has settled former commands. Only a launched step records its roots.
fn warm_build(dir: &Path, roots: &crate::exec::BuildRoots) -> Result<(SlotUse, Option<String>)> {
    let previous = crate::exec::BuildRoots::read(dir).context("reading the build slot's roots")?;
    let build = dir.join("build");
    if previous.as_ref() == Some(roots) && build.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Ok((SlotUse::Warm, None));
    }

    let generation = roots.generation;
    let reason = match previous {
        Some(old) if old.root != roots.root => "the builder's roots directory changed".into(),
        Some(old) if old.generation != generation => format!(
            "builder roots changed from generation {} to {generation}",
            old.generation
        ),
        Some(_) => "the build slot's output directory is missing or unusable".into(),
        None => format!("the build slot has no recorded roots generation (current: {generation})"),
    };
    crate::exec::BuildRoots::forget(dir).context("invalidating the build slot's roots")?;
    match build.symlink_metadata() {
        Ok(_) if fs::remove_dir(&build).is_ok() => {}
        Ok(_) => {
            // Rename without traversing old outputs, which can contain unreadable files.
            let tmp = dir.join("tmp");
            fs::create_dir_all(&tmp)?;
            ensure!(
                tmp.symlink_metadata()?.is_dir(),
                "invalid checkout scratch directory"
            );
            let stale = tempfile::Builder::new()
                .prefix(crate::exec::RETIRED_BUILD_PREFIX)
                .tempdir_in(tmp)?;
            fs::rename(&build, stale.path().join("build")).context("retiring the build slot")?;
            let _ = stale.keep();
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("checking the build slot"),
    }
    fs::create_dir(&build)?;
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
        let (slot, reason) = match self.exec.build_roots() {
            Some(roots) => warm_build(Path::new(dir), &roots)?,
            None => (SlotUse::Warm, None),
        };
        Ok((format!("{dir}/build"), slot, reason))
    }

    pub(super) async fn check_site(&mut self) -> Result<()> {
        #[cfg(test)]
        if self.cfg.script.is_some() {
            self.site_processors = Some(super::scripted::PROCESSORS);
            return Ok(());
        }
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
                Ok::<_, anyhow::Error>(ssh.processors().unwrap_or(usize::MAX))
            })
            .await??
        } else {
            std::thread::available_parallelism().map_or(usize::MAX, usize::from)
        };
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

    /// What the checks program at `path` says its version is, if it does. Its exit does not
    /// matter, here and over SSH: it says so also where a check of its health fails.
    pub(super) fn installed_version(&self, path: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(script) = &self.cfg.script {
            let wait = script.health.lock().unwrap().take();
            if let Some(wait) = wait {
                wait();
            }
            return fs::read_to_string(path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|health| health["version"].as_str().map(String::from));
        }
        if let Some(ssh) = &self.ssh {
            return ssh.version(path);
        }
        let mut command = Command::new(path);
        command.args(["health", "--json"]);
        let launcher = self.exec.unit_launcher()?;
        let out = launcher.unit_output("checks", &[], &mut command).ok()?;
        let health: Value = serde_json::from_slice(&out.stdout).ok()?;
        Some(health["version"].as_str()?.to_owned())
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

    /// Like [`Self::checkout_dir`], but when the directory no longer exists on disk
    /// resolves the longest existing ancestor and keeps the missing tail so settle checks
    /// stay scoped to that folder rather than falling back to `settle(None)`.
    pub(super) fn checkout_path(&self, result: &Value) -> Result<String> {
        let reported = field(result, "dir")?;
        if self.cfg.remote.is_some() {
            return self.checkout_dir(result);
        }
        let path = Path::new(reported);
        ensure!(path.is_absolute() || clean(path), "invalid tree directory");
        let full = self.cfg.root.join(path);
        match full.canonicalize() {
            Ok(real) => Ok(real.to_str().context("invalid tree path")?.into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut missing = Vec::new();
                let mut cur = full.as_path();
                loop {
                    match cur.canonicalize() {
                        Ok(mut base) => {
                            for name in missing.into_iter().rev() {
                                base.push(name);
                            }
                            return Ok(base.to_str().context("invalid tree path")?.into());
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            let Some(name) = cur.file_name() else {
                                return Err(e.into());
                            };
                            missing.push(name.to_os_string());
                            let Some(parent) = cur.parent() else {
                                return Err(e.into());
                            };
                            cur = parent;
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn tree_command(
        &self,
        cmd: &str,
        args: &[&str],
        input: Option<Value>,
    ) -> Result<(Option<i32>, Value)> {
        #[cfg(test)]
        if let Some(script) = &self.cfg.script {
            return script.command(cmd, args, input);
        }
        let mut told = self.tree_output(cmd, args, input)?;
        if cmd == "list" && told.0 == Some(2) && args.contains(&NO_SIZE) {
            // A tree from before the option: it is rolled on its own.
            let rest: Vec<_> = args.iter().copied().filter(|a| *a != NO_SIZE).collect();
            told = self.tree_output(cmd, &rest, None)?;
        }
        let (code, out) = told;
        Ok((
            code,
            serde_json::from_slice(&out).context("unreadable tree reply")?,
        ))
    }

    /// The exit and the output of a command of tree.
    fn tree_output(
        &self,
        cmd: &str,
        args: &[&str],
        input: Option<Value>,
    ) -> Result<(Option<i32>, Vec<u8>)> {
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
            return Ok((out.code, out.stdout.into_bytes()));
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
        // Only tree knows the path of a newly created checkout. Until it
        // replies, an interrupted mutation can affect any checkout.
        let launcher = self
            .exec
            .unit_launcher()
            .context("missing local launcher")?;
        let out = if cmd == "list" {
            launcher.unit_output("tree list", &[], &mut c)?
        } else {
            launcher.unit_output("tree", &[Path::new("/")], &mut c)?
        };
        drop(request);
        Ok((out.status.code(), out.stdout))
    }

    /// `checks change`, by the program `checks`, on the trees of each request: the exit and
    /// the result of each. One guarded process asks them all. It reads the requests, since
    /// those of a large change have no room in a command line.
    pub(super) fn checks_changes(
        &self,
        ws: &Workspace,
        checks: &str,
        requests: &[&Value],
    ) -> Result<Vec<(Option<i32>, Value)>> {
        #[cfg(test)]
        if let Some(script) = &self.cfg.script {
            return Ok(script.checks_changes(requests));
        }
        let lines: String = requests
            .iter()
            .map(|request| format!("{request}\n"))
            .collect();
        let (ok, stdout) = if let Some(ssh) = &self.ssh {
            let out = ssh
                .checks_each(checks, &lines)
                .map_err(|e| anyhow::anyhow!("checks change: {e:?}"))?;
            (out.ok, out.stdout.into_bytes())
        } else {
            let mut file = tempfile::NamedTempFile::new_in(&self.cfg.root)?;
            file.write_all(lines.as_bytes())?;
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", &format!("exec <\"$2\" || exit\n{CHECKS_EACH}")])
                .args(["sh", checks])
                .arg(file.path());
            let root = Path::new(ws.job.as_ref().unwrap_or(&ws.src));
            let launcher = self
                .exec
                .unit_launcher()
                .context("missing local launcher")?;
            let out = launcher.unit_output("checks", &[root], &mut command)?;
            (out.status.success(), out.stdout)
        };
        checks_answers(ok, &stdout, requests.len())
    }
}

/// Runs the program `$1` with `change` on each line of the input in turn. After each result
/// come a NUL, its exit and a NUL. The program gets no newline: a request can have the whole
/// size that it takes.
pub(crate) const CHECKS_EACH: &str = r#"while IFS= read -r request; do
  printf %s "$request" | "$1" change --json --request -
  printf '\0%s\0' "$?"
done"#;

/// The answers of [`CHECKS_EACH`] to `asked` requests. Its own exit says nothing of them, but
/// they count only if it ended well: a remote command can fail after the last one.
fn checks_answers(ok: bool, stdout: &[u8], asked: usize) -> Result<Vec<(Option<i32>, Value)>> {
    ensure!(ok, "checks change did not end well");
    let fields: Vec<_> = stdout.split(|b| *b == 0).collect();
    let (answers, rest) = fields.as_chunks::<2>();
    ensure!(
        // What follows the last NUL.
        matches!(rest, [rest] if rest.is_empty()) && answers.len() == asked,
        "checks change did not answer each request"
    );
    let answers = answers.iter().map(|[result, exit]| {
        let exit = std::str::from_utf8(exit)?.parse()?;
        // Without a result it can judge nothing, whatever its exit.
        let result = serde_json::from_slice(result).unwrap_or(Value::Null);
        Ok((Some(exit), result))
    });
    answers.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    #[tokio::test]
    async fn a_warm_build_slot_only_keeps_outputs_from_the_current_roots() {
        let place = tempfile::tempdir().unwrap();
        let root = place.path().canonicalize().unwrap();
        let builder = root.join("builder");
        let dir = root.join("checkout");
        let checkout = dir.to_str().unwrap();
        let output = dir.join("build/configured");
        fs::create_dir_all(dir.join("build")).unwrap();
        fs::write(&output, "legacy").unwrap();
        let first = serial_lane(&builder).await;
        let (build, slot, reason) = first.select_build_slot(checkout, "id", false).unwrap();
        assert_eq!(slot, SlotUse::Cold);
        assert!(reason.unwrap().contains("no recorded roots generation"));
        assert!(!output.exists());
        let ws = Workspace {
            src: format!("{checkout}/src"),
            build,
            tmp: format!("{checkout}/tmp/id"),
            job: Some(checkout.into()),
            clone: None,
            base_sha: None,
            slot: true,
        };
        first.exec.cleanup(&ws).unwrap();
        assert_eq!(fs::read_dir(dir.join("tmp")).unwrap().count(), 0);
        // Selection alone does not mark the build directory as used.
        assert_eq!(
            first.select_build_slot(checkout, "id", false).unwrap().1,
            SlotUse::Cold
        );

        fs::write(&output, "generation one").unwrap();
        let roots = first.exec.build_roots().unwrap();
        assert_eq!(roots.generation, 1);
        roots.record(&dir).unwrap();
        let selection = first.select_build_slot(checkout, "id", false).unwrap();
        assert_eq!((selection.1, selection.2), (SlotUse::Warm, None));
        assert_eq!(fs::read_to_string(&output).unwrap(), "generation one");

        let blocked = dir.join("build/unreadable");
        fs::create_dir(&blocked).unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o0)).unwrap();
        fs::write(builder.join("generation"), "2\n").unwrap();
        let second = serial_lane(&builder).await;
        let (build, slot, reason) = second.select_build_slot(checkout, "id", false).unwrap();
        assert_eq!(Path::new(&build), dir.join("build").as_path());
        assert_eq!(slot, SlotUse::Cold);
        assert_eq!(
            reason.as_deref(),
            Some("builder roots changed from generation 1 to 2")
        );
        assert!(!output.exists());
        let retired = fs::read_dir(dir.join("tmp"))
            .unwrap()
            .map(|entry| entry.unwrap().path().join("build/unreadable"))
            .find(|path| path.exists())
            .unwrap();
        fs::set_permissions(retired, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&output, "generation two").unwrap();
        second.exec.build_roots().unwrap().record(&dir).unwrap();
        let selection = second.select_build_slot(checkout, "id", false).unwrap();
        assert_eq!((selection.1, selection.2), (SlotUse::Warm, None));
        assert_eq!(fs::read_to_string(&output).unwrap(), "generation two");

        let other_root = root.join("other-builder");
        fs::create_dir(&other_root).unwrap();
        fs::write(other_root.join("generation"), "2\n").unwrap();
        let other = serial_lane(&other_root).await;
        let (_, slot, reason) = other.select_build_slot(checkout, "id", false).unwrap();
        assert_eq!(slot, SlotUse::Cold);
        assert_eq!(
            reason.as_deref(),
            Some("the builder's roots directory changed")
        );
        assert!(!output.exists());
    }

    #[test]
    fn each_request_has_its_exit_and_its_result() {
        let two = b"{\"areas\":[]}\n\x003\0lost\x00127\0";
        assert_eq!(
            checks_answers(true, two, 2).unwrap(),
            [(Some(3), json!({"areas":[]})), (Some(127), Value::Null)]
        );
        for (ok, stdout, asked) in [
            // All answers are there, and the command around them failed.
            (false, &two[..], 2),
            (true, two, 1),
            (true, two, 3),
            (true, &two[..two.len() - 1], 2),
            (true, b"{}\n\0\0", 1),
        ] {
            assert!(checks_answers(ok, stdout, asked).is_err(), "{ok} {asked}");
        }
        assert_eq!(checks_answers(true, b"", 0).unwrap(), []);
    }

    async fn serial_lane(root: &Path) -> Lane {
        let cfg = json!({"host":"build-a","root":root,"tree":"unused","checks":"unused",
            "toolchain":"example","resources":{"concurrency":0}});
        Lane::new(serde_json::from_value(cfg).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_serial_lane_clamps_startup_settings_when_the_site_count_is_known() {
        let root = tempfile::tempdir().unwrap();
        let mut lane = serial_lane(root.path()).await;
        let rules = lane.serial_jobs.get_mut().unwrap();
        Arc::make_mut(&mut rules.jobs_by_step).insert("test".into(), 5);
        let recipe =
            crate::Recipe::parse("repo='demo'\n[[step]]\nname='test'\nrun='true'").unwrap();
        for (count, expected) in [(None, 5), (Some(4), 4), (Some(8), 5)] {
            lane.site_processors = count;
            let rules = lane.serial_jobs.read().unwrap();
            assert_eq!(
                rules.jobs_for(&recipe.steps[0], lane.processors()),
                Ok(expected)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn placement_accepts_a_recipe_for_a_larger_execution_host() {
        let root = tempfile::tempdir().unwrap();
        let mut lane = serial_lane(root.path()).await;
        lane.site_processors = Some(2);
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
        lane.check_jobs(&recipe).unwrap();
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
