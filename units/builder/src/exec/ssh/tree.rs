//! Use the executor host's tree command and its checkout paths. The proxy
//! holds the durable artifact store. Only selected inputs cross to a job.
use super::*;

impl ShellExecutor {
    pub(crate) fn tree_command(
        &self,
        path: &str,
        cmd: &str,
        args: &[&str],
        request: Option<&serde_json::Value>,
    ) -> Result<Out, HostError> {
        let q = |s: &str| self.dialect.quote(s);
        let mut call = std::iter::once(path)
            .chain([cmd])
            .chain(args.iter().copied())
            .chain(["--json"])
            .map(q)
            .collect::<Vec<_>>()
            .join(" ");
        let ps = self.dialect == Dialect::PowerShell;
        if ps {
            call = format!("& {call}");
        }
        if let Some(body) = request {
            let data = q(&body.to_string());
            call = if ps {
                format!(
                    "$OutputEncoding = [Text.UTF8Encoding]::new($false)\n{data} | {call} --request -"
                )
            } else {
                format!("printf '%s' {data} | {call} --request -")
            };
        }
        if ps {
            call.push_str("\nexit $LASTEXITCODE");
        }
        self.exec_recorded(
            "tree",
            std::slice::from_ref(&self.work_dir),
            &call,
            GIT_TIMEOUT,
        )
    }
    pub(crate) fn prepare_tree(&self, build: &str, tmp: &str) -> Result<(), HostError> {
        supported(self.platform).map_err(|e| HostError::Failed(e.to_string()))?;
        self.reachable()?;
        self.mkdirs(build)?;
        self.mkdirs(tmp)
    }
    pub(crate) fn upload_tree(&self, src: &Path, dest: &str) -> Result<(), HostError> {
        self.mkdirs(dest)?;
        let io = |e: std::io::Error| HostError::Failed(e.to_string());
        for entry in std::fs::read_dir(src).map_err(io)? {
            let entry = entry.map_err(io)?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| HostError::Failed("invalid artifact name".into()))?;
            if name.contains(['/', '\\', ':']) {
                return Err(HostError::Failed("invalid artifact component".into()));
            }
            let path = format!("{dest}/{name}");
            let kind = entry.file_type().map_err(io)?;
            if kind.is_dir() {
                self.upload_tree(&entry.path(), &path)?;
            } else if kind.is_file() {
                self.copy_bundle(self.conn(), &entry.path(), &path)?;
            } else {
                return Err(HostError::Failed("invalid artifact type".into()));
            }
        }
        Ok(())
    }
}
