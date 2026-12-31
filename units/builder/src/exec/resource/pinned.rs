//! Only the supervisor selects remotes. Materialize gitlinks one by one
//! so a checkout cannot add a transport through .gitmodules.
use super::*;
use crate::cache::fetch_env;
use std::path::PathBuf;

pub(super) struct Input {
    pub tree: PathBuf,
    pub cargo: Option<PathBuf>,
    pub rustup: Option<PathBuf>,
    pub tools: Vec<PathBuf>,
}

impl Input {
    pub fn environment(&self, env: &mut Vec<(String, String)>) {
        env.push((
            "HGL_AI_RESOURCE_SRC".into(),
            self.tree.display().to_string(),
        ));
        if let Some(home) = &self.cargo {
            env.push(("CARGO_HOME".into(), home.display().to_string()));
            env.push(("CARGO_NET_OFFLINE".into(), "true".into()));
            env.push((
                "CARGO_TARGET_DIR".into(),
                home.join("target").display().to_string(),
            ));
        }
        if let Some(home) = &self.rustup {
            env.push(("RUSTUP_HOME".into(), home.display().to_string()));
        }
    }
}

impl Producer<'_> {
    pub(super) fn fetch_pin(&self, dep: &recipe::GitDependency, base: &Path) -> Result<Input> {
        let tree = base.join("pinned");
        fs::create_dir(&tree)?;
        self.checkout(&tree, &self.lane.cfg.git_urls[&dep.repo], &dep.rev, 0)?;
        let mut input = Input {
            tree,
            cargo: None,
            rustup: self.lane.exec.resource_rustup()?,
            tools: Vec::new(),
        };
        if let Some(lock) = &self.r.lock {
            let root = crate::log::open_dir(&input.tree)?;
            let lock = Path::new(lock);
            let manifest = lock.with_file_name("Cargo.toml");
            for path in [lock, &manifest] {
                ensure!(
                    crate::log::open_file(&root, path)?.metadata()?.is_file(),
                    "invalid Cargo input"
                );
            }
            // Cargo searches for configuration from cwd. Keep that directory
            // empty and separate from both the checkout and producer scratch.
            let run = base.join("fetch");
            let cargo = base.join("cargo");
            fs::create_dir(&run)?;
            fs::create_dir(&cargo)?;
            let home = crate::cache::service_home()?;
            let path = std::env::var_os("PATH").unwrap_or_default();
            let program = fetch_env::find_on_path(&path, "cargo").context("cargo not found")?;
            if fetch_env::rustup_proxy(&program, &path).is_none() {
                input.tools = super::super::toolchain::distribution(&program, &home);
            }
            if let Ok(bin) = home.join(".cargo/bin").canonicalize() {
                input.tools.push(bin);
            }
            let mut reads = vec![input.tree.as_path()];
            reads.extend(input.tools.iter().map(PathBuf::as_path));
            reads.extend(input.rustup.as_deref());
            let launcher = self
                .lane
                .exec
                .unit_launcher()
                .context("missing resource launcher")?;
            let launch = launcher.start("fetch", &[&run, &cargo], &reads)?;
            let mut vars = vec![
                ("HOME", run.as_os_str().to_owned()),
                ("TMPDIR", run.as_os_str().to_owned()),
                ("CARGO_HOME", cargo.as_os_str().to_owned()),
            ];
            if let Some(home) = &input.rustup {
                vars.push(("RUSTUP_HOME", home.as_os_str().to_owned()));
            }
            let mut cmd = fetch_env::command(&program, &run, &vars);
            cmd.args(["fetch", "--locked", "--manifest-path"])
                .arg(input.tree.join(manifest));
            let log = self
                .job
                .opts
                .log_dir
                .join(format!("@fetch-{}-{}.log", self.r.name, self.r.mode));
            let spec = crate::cap::CapSpec::new(recipe::DEFAULT_MEMCAP_GB << 30)
                .with_address_limit(false)
                .with_time(crate::config::parse_duration(recipe::DEFAULT_TIME).unwrap());
            let result = launch.run_piped(&cmd, spec, &log, self.cancel);
            ensure!(
                result.exit == Some(0)
                    && result.error.is_none()
                    && result.limit.is_none()
                    && !result.stopped
                    && !result.unreachable,
                "locked Cargo fetch failed"
            );
            input.cargo = Some(cargo);
        }
        Ok(input)
    }

    fn checkout(&self, dir: &Path, url: &str, rev: &str, depth: usize) -> Result<()> {
        ensure!(
            depth < 16 && crate::check_head(rev).is_ok(),
            "invalid resource pin"
        );
        let git = |args: &[&str]| -> Result<String> {
            ensure!(!self.cancel.is_cancelled(), "resource cancelled");
            let remote = Path::new(url);
            let read = (args[0] == "fetch" && remote.is_absolute()).then_some(remote);
            let out = self.lane.exec.resource_git(dir, args, read, self.cancel)?;
            ensure!(
                out.ok && !out.stdout.contains('\u{fffd}'),
                "resource git {} failed",
                args[0]
            );
            Ok(out.stdout)
        };
        git(&["init", "--quiet", "--template="])?;
        git(&["remote", "add", "origin", url])?;
        git(&[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--depth=1",
            "--",
            "origin",
            rev,
        ])?;
        git(&[
            "checkout",
            "--quiet",
            "--detach",
            "--no-recurse-submodules",
            rev,
        ])?;
        ensure!(
            git(&["rev-parse", "HEAD"])?
                .trim()
                .eq_ignore_ascii_case(rev),
            "wrong pinned commit"
        );
        let index = git(&["ls-files", "--stage", "-z"])?;
        for entry in index
            .split_terminator('\0')
            .filter_map(|s| s.strip_prefix("160000 "))
        {
            let (sha, path) = entry.split_once(" 0\t").context("invalid gitlink")?;
            let child = dir.join(path);
            ensure!(
                child.symlink_metadata()?.is_dir() && child.canonicalize()?.starts_with(dir),
                "invalid submodule directory"
            );
            // init resolves relative URLs against origin, without fetching.
            git(&["submodule", "init", "--", path])?;
            let modules = git(&[
                "config",
                "--null",
                "--file",
                ".gitmodules",
                "--get-regexp",
                r"^submodule\..*\.path$",
            ])?;
            let name = modules
                .split_terminator('\0')
                .find_map(|line| {
                    let (key, value) = line.split_once('\n')?;
                    if value == path {
                        key.strip_suffix(".path")
                    } else {
                        None
                    }
                })
                .context("missing submodule name")?;
            let remote = git(&[
                "config",
                "--local",
                "--null",
                "--get",
                &format!("{name}.url"),
            ])?;
            let allowed = self
                .lane
                .cfg
                .git_urls
                .values()
                .find(|u| Some(u.as_str()) == remote.strip_suffix('\0'))
                .context("submodule outside configured repositories")?;
            self.checkout(&child, allowed, sha, depth + 1)?;
        }
        fs::remove_dir_all(dir.join(".git"))?;
        Ok(())
    }
}
