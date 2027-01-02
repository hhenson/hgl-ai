//! Only the supervisor selects remotes. Materialize gitlinks one by one
//! so a checkout cannot add a transport through .gitmodules.
use super::*;
use crate::cache::fetch_env;
use std::path::PathBuf;

pub(super) struct Input {
    pub tree: PathBuf,
    pub cargo: Option<PathBuf>,
    pub rust: fetch_env::Rust,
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
        if let Some(home) = &self.rust.rustup_home {
            env.push(("RUSTUP_HOME".into(), home.display().to_string()));
        }
        if let Some(channel) = &self.rust.toolchain {
            env.push(("RUSTUP_TOOLCHAIN".into(), channel.clone()));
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
            rust: fetch_env::Rust::default(),
            tools: Vec::new(),
        };
        if let Ok(bin) = crate::cache::service_home()?
            .join(".cargo/bin")
            .canonicalize()
        {
            input.tools.push(bin);
        }
        if let Some(lock) = &self.r.lock {
            let log = self
                .job
                .opts
                .log_dir
                .join(format!("@fetch-{}-{}.log", self.r.name, self.r.mode));
            if let Err(error) = self.fetch_locked(&mut input, base, Path::new(lock), &log) {
                use std::io::Write;
                if let Ok(mut file) = File::options().append(true).create(true).open(&log) {
                    let _ = writeln!(file, "{error}");
                }
                return Err(error);
            }
        } else {
            input.rust = self
                .lane
                .exec
                .resource_rust(&input.tree, None, &self.job.opts.log_dir, self.cancel)
                .map_err(anyhow::Error::msg)?;
        }
        Ok(input)
    }

    fn fetch_locked(&self, input: &mut Input, base: &Path, lock: &Path, log: &Path) -> Result<()> {
        let root = crate::log::open_dir(&input.tree)?;
        let manifest = lock.with_file_name("Cargo.toml");
        for path in [lock, &manifest] {
            ensure!(
                crate::log::open_file(&root, path)?.metadata()?.is_file(),
                "invalid Cargo input"
            );
        }
        let manifest = input.tree.join(manifest);
        let lock = String::from_utf8(
            super::super::fetch::bounded_read(&input.tree.join(lock))
                .map_err(anyhow::Error::msg)?,
        )?;
        let cargo = base.join("cargo");
        fs::create_dir(&cargo)?;
        let gaps = || crate::cache::deps::cargo_gaps(&cargo, &lock).map_err(anyhow::Error::msg);
        // Validate sources before any online Cargo command.
        gaps()?;
        let home = crate::cache::service_home()?;
        let path = std::env::var_os("PATH").unwrap_or_default();
        let program = fetch_env::find_on_path(&path, "cargo").context("cargo not found")?;
        input.rust = self
            .lane
            .exec
            .resource_rust(
                &input.tree,
                Some((&manifest, &program)),
                &self.job.opts.log_dir,
                self.cancel,
            )
            .map_err(anyhow::Error::msg)?;
        if fetch_env::rustup_proxy(&program, &path).is_none() {
            input
                .tools
                .extend(super::super::toolchain::distribution(&program, &home));
        }
        let mut reads = vec![input.tree.as_path()];
        reads.extend(input.tools.iter().map(PathBuf::as_path));
        reads.extend(input.rust.rustup_home.as_deref());
        let launcher = self
            .lane
            .exec
            .unit_launcher()
            .context("missing resource launcher")?;
        // Each invocation searches for configuration from a fresh neutral cwd. Only the
        // answer of `locate-project` is read.
        let invoke = |action: &str, args: &[&str]| -> Result<String> {
            let run = base.join(action);
            fs::create_dir_all(run.join("home"))?;
            let mut vars = fetch_env::base(&run);
            if !cfg!(target_os = "macos") {
                // The explicit Homebrew CA bundle is specific to macOS.
                vars.retain(|(key, _)| !matches!(*key, "SSL_CERT_FILE" | "NODE_EXTRA_CA_CERTS"));
            }
            vars.extend(fetch_env::cargo(&cargo, &input.rust));
            let mut cmd = fetch_env::command(&program, &run, &vars);
            cmd.arg(action)
                .args(args)
                .arg("--manifest-path")
                .arg(&manifest);
            let spec = crate::cap::CapSpec::new(recipe::DEFAULT_MEMCAP_GB << 30)
                .with_address_limit(false)
                .with_time(crate::config::parse_duration(recipe::DEFAULT_TIME).unwrap());
            let launch = launcher.start("fetch", &[&run, &cargo], &reads)?;
            let (result, answer) = if action == "locate-project" {
                launch.run_query(&cmd, spec, log, self.cancel)
            } else {
                let result = launch.run_piped(&cmd, spec, log, self.cancel);
                (result, String::new())
            };
            ensure!(
                result.exit == Some(0)
                    && result.error.is_none()
                    && result.limit.is_none()
                    && !result.stopped
                    && !result.unreachable,
                "cargo {action} failed"
            );
            Ok(answer)
        };
        // A member may have a stale sibling lock. Ask Cargo which manifest
        // owns the workspace before allowing fetch to contact a registry.
        let located = invoke("locate-project", &["--workspace", "--offline"])?;
        let workspace = located.lines().find_map(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .and_then(|v| v["root"].as_str().map(PathBuf::from))
        });
        ensure!(
            workspace.as_ref() == Some(&manifest),
            "declared Cargo.lock is not the workspace lock"
        );
        invoke("fetch", &["--locked"])?;
        let remaining = gaps()?;
        ensure!(
            remaining.is_empty(),
            "{} locked packages missing or corrupt after fetch",
            remaining.missing.len()
        );
        input.cargo = Some(cargo);
        Ok(())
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
