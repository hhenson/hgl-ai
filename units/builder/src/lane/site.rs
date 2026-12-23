//! Operations at the execution site, including transfers across the SSH boundary.
use super::*;
use std::process::{Command, Stdio};

impl Lane {
    pub(super) async fn check_site(&self) -> Result<()> {
        if let Some(ssh) = self.ssh.clone() {
            let mut reachable = ssh.conn().watch();
            reachable.wait_for(|up| *up).await?;
            let remote = self
                .cfg
                .remote
                .as_ref()
                .context("remote configuration missing")?;
            let tree = remote.tree.clone().context("missing remote tree")?;
            let checks = self.checks()?.to_owned();
            tokio::task::spawn_blocking(move || ssh.check_commands(&tree, &checks)).await??;
        }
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

    pub(super) fn local_wrapper(&self) -> Option<&PathBuf> {
        self.cfg.sccache.as_ref().filter(|_| self.ssh.is_none())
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
    /// that its dependency fetch links.
    pub(super) fn cargo_home(&self, ws: &Workspace) -> Result<Option<CargoPaths>> {
        if self.exec.platform() != Platform::Linux {
            return Ok(None);
        }
        let home = format!("{}/cargo-home", ws.build);
        // cap opens each directory that it grants.
        self.prepare_tree(&home, &ws.tmp)?;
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

    /// `checks change` of this lane on the trees of `request`: its exit and its result. The
    /// request is a file on the execution site, since a large change has no room in a
    /// remote command line.
    pub(super) fn checks_change(
        &self,
        ws: &Workspace,
        request: &Value,
    ) -> Result<(Option<i32>, Value)> {
        const FILE: &str = "change.json";
        let staged = tempfile::tempdir_in(&self.cfg.root)?;
        let file = staged.path().join(FILE);
        fs::write(&file, serde_json::to_vec(request)?)?;
        let checks = self.checks()?;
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
