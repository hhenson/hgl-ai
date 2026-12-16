//! The private checkout and the four-verb D2 interface. No revision, file
//! name or command from the bus is ever passed to the privileged helper.
use super::*;
use crate::{Cmd, Output, service::Service};
use std::path::{Path, PathBuf};
use tokio::time::Instant;

const BIN: &str = "hgl-ai";
const LIMIT: usize = 128 * 1024;

pub(super) struct Local<'a> {
    pub sys: &'a dyn System,
    pub stage: PathBuf,
    pub src: PathBuf,
    pub target: PathBuf,
    pub url: String,
}

#[derive(Clone, Copy)]
enum Verb {
    Status,
    Check,
    Rollback,
}

#[derive(Debug, PartialEq)]
pub(super) struct Status {
    pub installed: String,
    pub previous: Option<String>,
    pub artifacts: Vec<String>,
    pub owed: bool,
}

pub(super) enum Inspection {
    Complete(Status),
    Incomplete { candidate: String, prior: String },
}

fn command(sys: &dyn System, cmd: Cmd) -> Result<Output> {
    let out = sys
        .run(&cmd.bounded_output(LIMIT as u64))
        .map_err(|_| other("deploy command unavailable"))?;
    if out.stdout_invalid || out.stdout.len() >= LIMIT || out.timed_out {
        return Err(other("invalid or incomplete deploy command result"));
    }
    Ok(out)
}

fn success(sys: &dyn System, cmd: Cmd) -> Result<String> {
    let out = command(sys, cmd)?;
    if !out.ok() {
        return Err(other("deploy command failed"));
    }
    Ok(out.stdout)
}

fn short(s: &str) -> bool {
    s.len() == 12
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn receipt(line: &str, verb: &str) -> Result<(String, String)> {
    let Some((a, b)) = line
        .strip_prefix(verb)
        .and_then(|s| s.strip_prefix(' '))
        .and_then(|s| s.split_once(" over "))
    else {
        return Err(other("missing helper receipt"));
    };
    if !short(a) || !short(b) {
        return Err(other("invalid helper commit"));
    }
    Ok((a.into(), b.into()))
}

fn parse(out: &Output) -> Result<Inspection> {
    let mut lines = out.stdout.lines();
    let error = out.stderr.lines().last().unwrap_or_default();
    if !out.ok()
        && matches!(
            error,
            "deploy: incomplete install, rollback required"
                | "deploy: incomplete rollback, rollback required"
        )
    {
        let last = lines.next_back().unwrap_or_default();
        let (candidate, prior) = if last.starts_with("rollback ") {
            let (p, c) = receipt(last, "rollback")?;
            (c, p)
        } else {
            receipt(last, "install")?
        };
        return Ok(Inspection::Incomplete { candidate, prior });
    }
    let owed = !out.ok();
    if owed
        && !matches!(
            error,
            "deploy: grants-owed, retry check"
                | "deploy: grants-failed, retry check"
                | "deploy: landing-owed, retry check"
                | "deploy: landing-failed, retry check"
        )
    {
        return Err(other("deploy status failed"));
    }
    let installed = lines
        .next()
        .and_then(|s| s.strip_prefix("installed "))
        .filter(|s| short(s))
        .ok_or_else(|| other("invalid installed stamp"))?;
    let previous = match lines.next().and_then(|s| s.strip_prefix("previous ")) {
        Some("none") => None,
        Some(s) if short(s) => Some(s.to_owned()),
        _ => return Err(other("invalid previous stamp")),
    };
    let mut artifacts = Vec::new();
    for name in lines.map_while(|s| s.strip_prefix("artifact ")) {
        if !matches!(
            name,
            BIN | "hgl-approve-and-merge" | "hgl-buildwatch" | "hgl-builder-step"
        ) || artifacts.iter().any(|n| n == name)
        {
            return Err(other("invalid deploy artifact"));
        }
        artifacts.push(name.to_owned());
    }
    if !artifacts.iter().any(|n| n == BIN) {
        return Err(other("missing deploy binary"));
    }
    Ok(Inspection::Complete(Status {
        installed: installed.into(),
        previous,
        artifacts,
        owed,
    }))
}

/// Rollout check before any credential, bus connection or daemon startup.
/// Never repair debt or issue a check ticket from the verifier.
pub fn verify_helper(sys: &dyn System) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let out = Local::supervised(sys, Verb::Status, deadline, Instant::now)?;
    if !out.ok() || !matches!(parse(&out)?, Inspection::Complete(_)) {
        return Err(other("supervised deployment status failed"));
    }
    Ok(())
}

impl Local<'_> {
    fn git(&self, args: &[&str]) -> Cmd {
        Cmd::new("/usr/bin/git")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .cwd(&self.src)
            .args(args.iter().copied())
            .timeout(Duration::from_secs(120))
    }

    fn remote(&self, args: &[&str]) -> Result<String> {
        // Git also honors url.*.insteadOf before opening a connection. A
        // private config may supply credentials, never a different repository.
        let effective = success(
            self.sys,
            self.git(&["ls-remote", "--get-url", "--", &self.url]),
        )?;
        if effective.trim_end() != self.url {
            return Err(other("deployment Forge URL was rewritten"));
        }
        success(
            self.sys,
            self.git(args)
                .env("GIT_CONFIG_COUNT", "2")
                .env("GIT_CONFIG_KEY_0", "http.followRedirects")
                .env("GIT_CONFIG_VALUE_0", "false")
                .env(
                    "GIT_CONFIG_KEY_1",
                    format!("http.{}.followRedirects", self.url),
                )
                .env("GIT_CONFIG_VALUE_1", "false"),
        )
    }

    pub fn still_main(&self, main: &str) -> Result<bool> {
        let advertised = self.remote(&[
            "ls-remote",
            "--refs",
            "--exit-code",
            "--",
            &self.url,
            "refs/heads/main",
        ])?;
        Ok(advertised.trim_end() == format!("{main}\trefs/heads/main"))
    }

    pub fn fetch(&self) -> Result<String> {
        self.sys.mkdir(&self.src).map_err(io_at(&self.src))?;
        if !self.sys.exists(&self.src.join(".git")) {
            success(self.sys, self.git(&["init", "--quiet"]))?;
        }
        self.remote(&[
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--quiet",
            "--",
            &self.url,
            "+refs/heads/main:refs/remotes/origin/main",
        ])?;
        let sha = success(
            self.sys,
            self.git(&["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"]),
        )?;
        let sha = sha.trim();
        hgl_ai_proto::check_head(sha).map_err(|_| other("invalid Forge main"))?;
        Ok(sha.into())
    }

    pub fn resolve(&self, stamp: &str) -> Result<String> {
        if !short(stamp) {
            return Err(other("invalid deploy stamp"));
        }
        let names = success(
            self.sys,
            self.git(&["rev-parse", &format!("--disambiguate={stamp}")]),
        )?;
        let id = names.trim();
        if !id.starts_with(stamp)
            || hgl_ai_proto::check_head(id).is_err()
            || success(self.sys, self.git(&["cat-file", "-t", id]))?.trim() != "commit"
        {
            return Err(other("unknown or ambiguous deploy stamp"));
        }
        Ok(id.into())
    }

    pub fn descends(&self, base: &str, main: &str) -> Result<bool> {
        match command(
            self.sys,
            self.git(&["merge-base", "--is-ancestor", base, main]),
        )?
        .code
        {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(other("cannot verify ancestry")),
        }
    }

    pub fn build(&self, main: &str, files: &[String]) -> Result<()> {
        success(
            self.sys,
            self.git(&["checkout", "--quiet", "--force", "--detach", main]),
        )?;
        success(self.sys, self.git(&["clean", "-ffdxq"]))?;
        success(
            self.sys,
            Cmd::new("/usr/bin/chrt")
                .args([
                    "-i",
                    "0",
                    "/usr/bin/ionice",
                    "-c",
                    "3",
                    "cargo",
                    "build",
                    "--quiet",
                    "--release",
                    "--locked",
                    "-j",
                    "8",
                    "-p",
                    BIN,
                ])
                .cwd(&self.src)
                .env("HGL_AI_BUILD_COMMIT", main)
                .env("CARGO_TARGET_DIR", self.target.display().to_string())
                .timeout(Duration::from_secs(3000)),
        )?;
        for name in files {
            if name == BIN {
                // Cargo hard-links the executable into release/. Copy into a fresh
                // staging inode. D2 independently bounds and snapshots the copy.
                let binary = self.target.join("release").join(BIN);
                let size = success(
                    self.sys,
                    Cmd::new("/usr/bin/stat")
                        .args(["-c", "%s"])
                        .arg(binary.display().to_string()),
                )?;
                if !size
                    .trim()
                    .parse::<u64>()
                    .is_ok_and(|n| (1..=512 * 1024 * 1024).contains(&n))
                {
                    return Err(other("invalid deploy binary size"));
                }
                let tmp = self.stage.join(".binary");
                self.sys.remove_file(&tmp).map_err(io_at(&tmp))?;
                self.sys.copy_file(&binary, &tmp).map_err(io_at(&tmp))?;
                self.sys
                    .rename(&tmp, &self.stage.join(BIN))
                    .map_err(io_at(&tmp))?;
            } else {
                let data = self
                    .sys
                    .read_secret_file(&self.src, &Path::new("packaging").join(name), 1024 * 1024)
                    .map_err(|_| other("invalid packaging helper"))?
                    .filter(|d| !d.is_empty())
                    .ok_or_else(|| other("missing packaging helper"))?;
                self.sys
                    .write(&self.stage.join(name), &data, 0o700)
                    .map_err(io_at(&self.stage))?;
            }
        }
        Ok(())
    }

    fn helper(verb: Verb, until: Option<Instant>) -> Cmd {
        let arg = match verb {
            Verb::Status => "status",
            Verb::Check => "check",
            Verb::Rollback => "rollback",
        };
        let cmd = Cmd::new("/usr/bin/sudo").args(["-n", "/usr/local/sbin/hgl-ai-deploy"]);
        match until {
            Some(end) => cmd.args(["--supervised", arg]).finish_by(end.into_std()),
            None => cmd.arg(arg).timeout(Duration::from_secs(600)),
        }
    }

    fn supervised(
        sys: &dyn System,
        verb: Verb,
        deadline: Instant,
        now: impl Fn() -> Instant,
    ) -> Result<Output> {
        let start = now();
        let limit = if matches!(verb, Verb::Status) {
            15
        } else {
            600
        };
        let until = deadline.min(start + Duration::from_secs(limit));
        if start >= until {
            return Err(other("deploy inspection deadline expired"));
        }
        let out = command(sys, Self::helper(verb, Some(until)))?;
        if now() >= until {
            return Err(other("deploy inspection deadline expired"));
        }
        // An old helper or a sudo policy replacing stdin cannot
        // supervise recovery. Never trust its status or enable a switch.
        if !out.stderr.lines().any(|line| line == "deploy: supervised") {
            return Err(other("missing deployment supervisor"));
        }
        Ok(out)
    }

    pub fn inspect(&self, deadline: Instant, now: impl Fn() -> Instant) -> Result<Inspection> {
        let invoke = |verb| Self::supervised(self.sys, verb, deadline, &now);
        let status = parse(&invoke(Verb::Status)?)?;
        if matches!(&status, Inspection::Complete(s) if s.owed) {
            // Debt repair shares this observation window. It never issues
            // a ticket. Only a fresh status can prove the debt cleared.
            invoke(Verb::Check)?;
            return parse(&invoke(Verb::Status)?);
        }
        Ok(status)
    }

    pub fn check(&self, main: &str, base: &str) -> Result<()> {
        let out = command(self.sys, Self::helper(Verb::Check, None))?;
        if out.ok() {
            let (target, prior) = receipt(
                out.stdout.lines().next_back().unwrap_or_default(),
                "checked",
            )?;
            if self.resolve(&target)? == main && self.resolve(&prior)? == base {
                return Ok(());
            }
        }
        Err(other("check refused"))
    }

    pub fn rollback(&self) {
        let _ = command(self.sys, Self::helper(Verb::Rollback, None));
    }

    pub fn install(&self, reservation: std::fs::File) {
        let cmd = Cmd::new("/usr/bin/sudo")
            .args([
                "-n",
                "/usr/local/sbin/hgl-ai-deploy",
                "--reserved",
                "install",
            ])
            .bounded_output(LIMIT as u64)
            .finish_by((Instant::now() + Duration::from_secs(600)).into_std());
        let _ = self.sys.run_reserved(&cmd, reservation);
    }

    // A pre-switch helper may still be waiting to enter D2. Do not treat
    // the old journal as conclusive until its reservation has gone away.
    pub fn install_in_flight(&self) -> Result<bool> {
        let path = &self.sys.env().exe;
        let file = std::fs::File::open(path).map_err(io_at(path))?;
        match file.try_lock_shared() {
            Ok(()) => {
                file.unlock().map_err(io_at(path))?;
                Ok(false)
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(io_at(path)(e)),
        }
    }

    /// Atomic rename changes the executable's ctime. A service can already
    /// have restarted while D2 checks grants or while this process is down.
    pub fn switched_at(&self) -> Result<i64> {
        let stamp = success(
            self.sys,
            Cmd::new("/usr/bin/stat")
                .args(["-c", "%z"])
                .arg(self.sys.env().exe.display().to_string()),
        )?;
        chrono::DateTime::parse_from_str(stamp.trim(), "%Y-%m-%d %H:%M:%S%.f %z")
            .map(|t| t.timestamp_micros())
            .map_err(|_| other("invalid executable change time"))
    }

    // A manual handover releases the manager lock before the successor's
    // first heartbeat. Check both actual cgroups even if all signed records
    // still describe the incumbent. A/B share a slice in the user manager.
    pub fn standby_free(&self, service: Service, pid: u32) -> bool {
        use crate::service::Slot;
        let Ok(membership) = self
            .sys
            .read_to_string(&PathBuf::from(format!("/proc/{pid}/cgroup")))
        else {
            return false;
        };
        let Some(relative) = membership
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))
        else {
            return false;
        };
        if relative
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
        {
            return false;
        }
        let path = Path::new("/sys/fs/cgroup").join(relative);
        let Some(slot) = [Slot::A, Slot::B]
            .into_iter()
            .find(|slot| path.ends_with(slot.name(service)))
        else {
            return false;
        };
        let other = path.with_file_name(slot.other().name(service));
        let free = match self.sys.read_to_string(&other.join("cgroup.events")) {
            Ok(events) => events.lines().any(|line| line == "populated 0"),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        free && self
            .sys
            .read_to_string(&path.join("cgroup.events"))
            .is_ok_and(|events| events.lines().any(|line| line == "populated 1"))
    }

    // Read-only system bus properties. A start timestamp survives process
    // death, so it is evidence only while the unit is running.
    pub fn started(&self, service: Service, since_us: i64) -> bool {
        let path = format!(
            "/org/freedesktop/systemd1/unit/hgl_2dai_2d{}_2eservice",
            service.short()
        );
        let get = |interface, property| {
            success(
                self.sys,
                Cmd::new("/usr/bin/busctl")
                    .args([
                        "get-property",
                        "org.freedesktop.systemd1",
                        &path,
                        interface,
                        property,
                    ])
                    .timeout(Duration::from_secs(5)),
            )
            .ok()
        };
        let Some(time) = get("org.freedesktop.systemd1.Service", "ExecMainStartTimestamp") else {
            return false;
        };
        time.trim()
            .strip_prefix("t ")
            .and_then(|s| s.parse::<i64>().ok())
            .is_some_and(|t| t > since_us)
            && get("org.freedesktop.systemd1.Unit", "SubState")
                .is_some_and(|s| s.trim() == "s \"running\"")
    }
}
