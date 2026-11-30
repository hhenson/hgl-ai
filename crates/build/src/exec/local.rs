//! This host: steps run as `sh -c RUN` under `hgl-ai cap` (memory and time), checkouts
//! under `<work_root>/builder/`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hgl_ai_cap::{CapCommand, CapSpec};
use hgl_ai_proto::build::Platform;
use hgl_ai_tree::Git;

use super::{
    ARTIFACT_FILES, ARTIFACT_LIMIT, Cancel, Checkout, Executor, HostError, HostOps, Out, Prep,
    Probe, StepRun, StepSpec, Workspace, checkout, expand_vars, remove_job, wildcard,
};

pub struct Local {
    platform: Platform,
    /// `<work_root>/builder`: clones and job directories.
    root: PathBuf,
    sdk: BTreeMap<String, String>,
    git: Git,
}

impl Local {
    pub fn new(root: PathBuf, sdk: BTreeMap<String, String>, git: Git) -> Local {
        Local {
            platform: Platform::current().unwrap_or(Platform::Linux),
            root,
            sdk,
            git,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn profiled_step(
        &self,
        ws: &Workspace,
        step: &StepSpec,
        log: &Path,
        cancel: &Cancel,
        cap: CapSpec,
    ) -> std::io::Result<StepRun> {
        use hgl_ai_seatbelt::{Launch, Mode, Network, Role, service_home};
        let home = service_home()?;
        // Only the supervisor knows the grant roots. A recipe's cwd and env may
        // select paths inside them but must never widen the profile.
        let work = Path::new(ws.job.as_ref().unwrap_or(&ws.src));
        let scratch = if ws.job.is_some() {
            work
        } else {
            Path::new(&ws.tmp)
        };
        let cache = home.join(".cache/hgl-ai/seatbelt-builder");
        std::fs::create_dir_all(&cache)?;
        let mut run = Launch::new(
            Role::BuilderStep,
            Network::Local,
            Mode::MultiUser,
            work,
            &cache,
            scratch,
            None,
        )?;
        if ws.job.is_none() {
            run.grant(Path::new(&ws.build), true)?;
        }
        if let Some(clone) = &ws.clone {
            run.grant(Path::new(clone), false)?;
        }
        if let Some(slot) = &step.cargo_slot {
            if slot.parent() != Some(self.cargo_cache_dir().as_path()) {
                return Err(std::io::Error::other("unexpected Cargo lease directory"));
            }
            std::fs::create_dir_all(slot)?;
            run.grant(slot, true)?;
        }
        for sdk in self.sdk.keys().filter_map(|k| self.sdk(k)) {
            run.grant(Path::new(&sdk), false)?;
        }
        run.toolchain(&home)?;
        run.set_env("CARGO_HOME", cache.join("cargo"));
        run.set_env("npm_config_cache", cache.join("npm"));
        // Recipe variables reach only env inside the sandbox, never the launcher
        // or dynamic loader. Drop the daemon's credentials before starting sh.
        let mut cmd = run.command("/usr/bin/env")?;
        cmd.arg("-i");
        for name in ["PATH", "LANG", "LC_ALL", "DEVELOPER_DIR"] {
            if let Some(val) = std::env::var_os(name) {
                let mut pair = std::ffi::OsString::from(format!("{name}="));
                pair.push(val);
                cmd.arg(pair);
            }
        }
        for (key, value) in &step.env {
            if key.is_empty() || key.starts_with('-') || key.contains('=') {
                return Err(std::io::Error::other("invalid recipe environment name"));
            }
            cmd.arg(format!("{key}={value}"));
        }
        for (key, val) in &run.env {
            let mut pair = key.clone();
            pair.push("=");
            pair.push(val);
            cmd.arg(pair);
        }
        let src = Path::new(&ws.src).canonicalize()?;
        let cwd = src.join(&step.cwd).canonicalize()?;
        if !cwd.starts_with(&src) || !src.starts_with(work.canonicalize()?) {
            return Err(std::io::Error::other("step cwd outside checkout"));
        }
        cmd.args(["/bin/sh", "-c", &step.script]).current_dir(cwd);
        let mut result = run_capped(&cmd, cap, log, cancel);
        if result.exit != Some(0)
            && result.error.is_none()
            && result.limit.is_none()
            && !result.stopped
        {
            result.error = Some(step_diagnostic(log));
        }
        Ok(result)
    }

    fn cargo_cache_dir(&self) -> PathBuf {
        self.root.join("cargo-cache").join(self.platform.as_str())
    }
}

/// A foreground step inherits the calling seat's confinement. Daemon jobs
/// always need the builder-step policy, including its narrower access.
fn needs_step_profile(
    platform: Platform,
    daemon_job: bool,
    is_confined: impl FnOnce() -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    if platform != Platform::Macos {
        return Ok(false);
    }
    if daemon_job {
        return Ok(true);
    }
    Ok(!is_confined()?)
}

impl HostOps for Local {
    fn lock_clone(&self, clone: &str) -> Result<super::CloneGuard, HostError> {
        // A file beside the clone: across processes (a builder and `build shell`).
        let l = crate::lock::FileLock::lock(Path::new(&format!("{clone}.lock")))
            .map_err(|e| HostError::Failed(format!("locking {clone}: {e}")))?;
        Ok(Box::new(l))
    }

    fn exists(&self, path: &str) -> Result<bool, HostError> {
        Ok(std::fs::symlink_metadata(path).is_ok())
    }
    fn mkdirs(&self, path: &str) -> Result<(), HostError> {
        std::fs::create_dir_all(path).map_err(|e| HostError::Failed(format!("{path}: {e}")))
    }
    fn remove(&self, path: &str) -> Result<(), HostError> {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(HostError::Failed(format!("reading {path}: {e}"))),
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(path)
                .map_err(|e| HostError::Failed(format!("removing {path}: {e}"))),
            Ok(_) => std::fs::remove_file(path)
                .map_err(|e| HostError::Failed(format!("removing {path}: {e}"))),
        }
    }
}

/// Keep the command's own final diagnostic within the summary's output budget.
fn step_diagnostic(log: &Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let tail = || -> std::io::Result<String> {
        let mut file = std::fs::File::open(log)?;
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(4096)))?;
        let mut bytes = Vec::new();
        file.take(4096).read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes);
        // A partial first line could begin in the middle of a secret.
        let complete = if len > 4096 {
            text.split_once('\n').map_or("", |(_, rest)| rest)
        } else {
            &text
        };
        let line = complete
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("see step log");
        Ok(hgl_ai_proto::redact::single_line(line.trim(), 384))
    };
    format!(
        "Seatbelt builder-step: {}",
        tail().unwrap_or_else(|_| "see step log".into())
    )
}

/// User and system time of reaped children so far.
fn children_cpu() -> Duration {
    // SAFETY: `ru` is a valid rusage to write into.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut ru) } != 0 {
        return Duration::ZERO;
    }
    let tv = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec.max(0) as u64) + Duration::from_micros(t.tv_usec.max(0) as u64)
    };
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// Run `cmd` under `spec` with stdout and stderr into `log`. The shared runner of local
/// steps and of `build shell`'s probes.
pub fn run_capped(cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
    let started = Instant::now();
    let mut r = StepRun {
        cap: Some(spec.mem_bytes),
        ..StepRun::default()
    };
    let file = match std::fs::File::create(log) {
        Ok(f) => f,
        Err(e) => {
            r.error = Some(format!("{}: {e}", log.display()));
            return r;
        }
    };
    let err = match file.try_clone() {
        Ok(f) => f,
        Err(e) => {
            r.error = Some(format!("{}: {e}", log.display()));
            return r;
        }
    };
    let before = children_cpu();
    let child = CapCommand::new(spec, cmd)
        .stdin(Stdio::null())
        .stdout(file)
        .stderr(err)
        .spawn();
    let child = match child {
        Ok(c) => c,
        Err(e) => {
            r.error = Some(format!("starting the step: {e}"));
            return r;
        }
    };
    let stopper = child.stopper();
    let _hook = cancel.hook(move || stopper.stop());
    match child.wait() {
        Ok(o) => {
            r.exit = Some(o.status);
            r.peak = o.peak_bytes;
            r.stopped = o.stopped;
            r.limit = if o.memory_limit {
                Some("memory")
            } else if o.time_limit {
                Some("time")
            } else {
                None
            };
            if !o.started {
                r.error = Some(o.report(&spec).join("; "));
            }
        }
        Err(e) => r.error = Some(format!("waiting for the step: {e}")),
    }
    r.cpu = Some(children_cpu().saturating_sub(before));
    r.wall = started.elapsed();
    r
}

impl Executor for Local {
    fn kind(&self) -> &'static str {
        "local"
    }

    fn platform(&self) -> Platform {
        self.platform
    }

    fn sdk(&self, name: &str) -> Option<String> {
        self.sdk.get(name).map(|p| {
            hgl_ai_config::expand(p)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| p.clone())
        })
    }

    fn sdk_names(&self) -> Vec<String> {
        self.sdk.keys().cloned().collect()
    }

    fn has_tool(&self, tool: &str) -> Result<bool, HostError> {
        Ok(find_on_path(tool).is_some())
    }

    fn git(&self, cwd: &str, args: &[&str]) -> Result<Out, HostError> {
        let o = self
            .git
            .output(Path::new(cwd), args)
            .map_err(|e| HostError::Failed(e.to_string()))?;
        Ok(Out {
            ok: o.ok,
            code: o.code,
            stdout: o.stdout,
            stderr: o.stderr,
        })
    }

    fn prepare(&self, c: &Checkout) -> Result<Workspace, Prep> {
        checkout(self, &self.root.display().to_string(), c)
    }

    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(&step.script)
            .current_dir(Path::new(&ws.src).join(&step.cwd));
        for (k, v) in &step.env {
            cmd.env(k, v);
        }
        let spec = CapSpec::new(step.mem_bytes)
            .with_time(step.time)
            .with_address_limit(step.address_limit);
        needs_step_profile(
            self.platform,
            ws.job.is_some(),
            hgl_ai_seatbelt::probe::is_confined,
        )
        .and_then(|required| {
            if required {
                self.profiled_step(ws, step, log, cancel, spec)
            } else {
                Ok(run_capped(&cmd, spec, log, cancel))
            }
        })
        .unwrap_or_else(|e| StepRun {
            error: Some(format!("Seatbelt builder-step: {e}")),
            ..Default::default()
        })
    }

    fn collect(
        &self,
        ws: &Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        dest: &Path,
        cancel: &Cancel,
    ) -> Vec<PathBuf> {
        let base = Path::new(&ws.src).join(cwd);
        let mut out = Vec::new();
        let mut total = 0u64;
        for p in patterns {
            let p = expand_vars(p, env);
            let full = if Path::new(&p).is_absolute() {
                PathBuf::from(&p)
            } else {
                base.join(&p)
            };
            let (dir, pat) = match (full.parent(), full.file_name()) {
                (Some(d), Some(f)) => (d.to_path_buf(), f.to_string_lossy().into_owned()),
                _ => continue,
            };
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut names: Vec<_> = rd
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| wildcard(&pat, n))
                .collect();
            names.sort();
            for n in names {
                if out.len() >= ARTIFACT_FILES || cancel.is_cancelled() {
                    return out;
                }
                let from = dir.join(&n);
                let len = std::fs::metadata(&from).map(|m| m.len()).unwrap_or(0);
                if total + len > ARTIFACT_LIMIT {
                    continue;
                }
                if std::fs::create_dir_all(dest).is_err() {
                    return out;
                }
                let to = dest.join(&n);
                if std::fs::copy(&from, &to).is_ok() {
                    total += len;
                    out.push(to);
                }
            }
        }
        out
    }

    fn cleanup(&self, ws: &Workspace) -> Result<(), HostError> {
        remove_job(self, ws)
    }

    fn clean_all(&self) -> Result<(), HostError> {
        let jobs = self.root.join("jobs");
        let Ok(rd) = std::fs::read_dir(&jobs) else {
            return Ok(());
        };
        for e in rd.flatten() {
            let ws = Workspace {
                src: e.path().join("src").display().to_string(),
                build: String::new(),
                tmp: String::new(),
                job: Some(e.path().display().to_string()),
                clone: None,
                base_sha: None,
            };
            self.remove(ws.job.as_deref().unwrap_or_default())?;
        }
        // Worktrees of removed job directories.
        if let Ok(rd) = std::fs::read_dir(self.root.join("clones")) {
            for e in rd.flatten() {
                let _ = self.git(&e.path().display().to_string(), &["worktree", "prune"]);
            }
        }
        Ok(())
    }

    fn cargo_cache_slots(&self) -> Result<Vec<String>, HostError> {
        let dir = self.cargo_cache_dir();
        let error = |e| HostError::Failed(format!("listing Cargo cache {}: {e}", dir.display()));
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(error(e)),
        };
        let mut slots = Vec::new();
        for entry in entries {
            let entry = entry.map_err(error)?;
            if entry.file_type().map_err(error)?.is_dir()
                && let Ok(name) = entry.file_name().into_string()
            {
                slots.push(name);
            }
        }
        Ok(slots)
    }

    fn cargo_cache_path(&self, slot: &str) -> String {
        self.cargo_cache_dir().join(slot).display().to_string()
    }

    fn cargo_cache_size(&self, path: &str) -> Result<u64, HostError> {
        Ok(hgl_ai_tree::dir_size(Path::new(path)))
    }

    fn remove_cargo_cache(&self, path: &str) -> Result<(), HostError> {
        self.remove(path)
    }

    fn probe(&self, tools: &[String]) -> Result<Probe, HostError> {
        let mut p = Probe {
            free_gb: free_gb(&self.root),
            ..Probe::default()
        };
        for t in tools {
            if let Some(v) = version(t) {
                p.toolchains.insert(t.clone(), v);
            }
        }
        Ok(p)
    }

    fn shell(&self, ws: &Workspace, env: &[(String, String)]) -> std::io::Result<i32> {
        let sh = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let mut c = Command::new(sh);
        c.arg("-i").current_dir(&ws.src);
        for (k, v) in env {
            c.env(k, v);
        }
        Ok(c.status()?.code().unwrap_or(1))
    }
}

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The first line of `tool --version`.
fn version(tool: &str) -> Option<String> {
    find_on_path(tool)?;
    let o = Command::new(tool)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = if o.stdout.is_empty() {
        o.stderr
    } else {
        o.stdout
    };
    String::from_utf8_lossy(&text)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(120).collect())
}

/// Free space of the file system holding `p` (or its nearest existing parent), in GB
/// (10^9 bytes, as `doctor` and the bridge count it).
pub fn free_gb(p: &Path) -> Option<u64> {
    let mut p = p.to_path_buf();
    while !p.exists() {
        p = p.parent()?.to_path_buf();
    }
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: `c` is a valid C string and `s` a valid statvfs to write into.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    let bytes = (s.f_bavail as u64).saturating_mul(s.f_frsize as u64);
    Some(bytes / 1_000_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn confined_foreground_steps_inherit_the_profile_and_unknown_membership_fails_closed() {
        let mac = Platform::Macos;
        assert!(!needs_step_profile(mac, false, || Ok(true)).unwrap());
        assert!(needs_step_profile(mac, false, || Ok(false)).unwrap());
        assert!(needs_step_profile(mac, false, || Err(std::io::Error::other("unknown"))).is_err());
        assert!(
            needs_step_profile(mac, true, || panic!(
                "daemon job must apply its own profile"
            ))
            .unwrap()
        );
        assert!(
            !needs_step_profile(Platform::Linux, false, || panic!("Linux has no Seatbelt"))
                .unwrap()
        );
    }

    #[test]
    fn builder_step_reason_bounds_and_redacts_the_command_error() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let secret = format!("ghp_{}", "a".repeat(36));
        std::fs::write(
            log.path(),
            format!(
                "{}\ntool denied {secret}\x1b {}",
                "x".repeat(5100),
                "z".repeat(800)
            ),
        )
        .unwrap();
        let message = step_diagnostic(log.path());
        assert!(message.starts_with("Seatbelt builder-step: tool denied [redacted]"));
        assert!(!message.contains(&secret) && !message.contains('\x1b'));
        assert!(message.len() < 420);
    }
}
