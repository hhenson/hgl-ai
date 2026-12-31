use super::*;

impl Lane {
    pub fn shell_marker(&self, user: &str) -> Result<PathBuf> {
        crate::build::check_build_id(user)?;
        Ok(self.cfg.root.join("shell-users").join(user))
    }

    /// Hold the marker of `user` while its process lives. It is on the disk before tree is
    /// asked for a checkout: with neither a marker nor a build nobody would free that one.
    pub fn hold_shell_marker(&self, user: &str) -> Result<(PathBuf, crate::lock::FileLock)> {
        let marker = self.shell_marker(user)?;
        let dir = marker.parent().context("invalid shell marker")?;
        crate::durable::make_dir(dir)?;
        let held = crate::lock::FileLock::lock_file(&marker)?;
        fs::File::open(&marker)?.sync_all()?;
        crate::durable::sync(dir)?;
        Ok((marker, held))
    }

    /// Free the checkouts whose user is no build and has ended: a shell, or a recipe
    /// activation whose command would not end. With `main`, only the main checkout of that
    /// repository: a build that needs it waits for no other.
    pub fn reclaim_shells(&self, main: Option<&str>) -> Result<()> {
        let dir = self.cfg.root.join("shell-users");
        if !dir.exists() {
            return Ok(());
        }
        let mut users = Vec::new();
        for item in fs::read_dir(dir)? {
            let user = item?
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("bad shell user"))?;
            users.push(user);
        }
        if let Some(repo) = main
            && !users.is_empty()
        {
            let key = format!("{}={repo}", self.cfg.host);
            let rows = self.listed()?;
            let rows = rows.as_array().context("invalid tree list")?;
            users.retain(|user| {
                rows.iter().any(|row| {
                    row["host"] == self.cfg.host
                        && row["key"] == key
                        && row["user"]["kind"] == "build"
                        && row["user"]["build"] == *user
                })
            });
        }
        let mut result = Ok(());
        for user in users {
            let reclaim = || -> Result<()> {
                let path = self.shell_marker(&user)?;
                // Another sweep can have removed the file, and its user made it again.
                if let Some(held) = crate::lock::FileLock::try_lock_existing(&path)?
                    && held.is_at(&path)
                    && self.free_owned(&user)?
                {
                    fs::remove_file(path)?;
                }
                Ok(())
            };
            result = result.and(reclaim());
        }
        result
    }
}
