//! Use the executor host's tree command and its checkout paths. The proxy
//! holds the durable artifact store. Only selected inputs cross to a job.
use super::*;

// Local's linked_tree, on the remote: match tree's worktrees/<name> registration in
// both directions. A .git file alone could name another checkout's clone.
const TREE_CLONE: &str = r#"tree_clone() {
  link=$src/.git
  [ -f "$link" ] && [ ! -L "$link" ] || return 1
  text=$(cat "$link") && dir=${text#gitdir: } && [ "$dir" != "$text" ] || return 1
  case $dir in /*) ;; *) dir=$src/$dir ;; esac
  dir=$(cd "$dir" && pwd -P) || return 1
  common=${dir%/worktrees/*}
  root=${common%/clones/*}
  name=${common##*/}
  case $name in "" | .* | *[!A-Za-z0-9._-]*) return 1 ;; esac
  [ "$dir" = "$common/worktrees/${dir##*/}" ] && [ "$common" = "$root/clones/$name" ] || return 1
  case $src in "$root"/clones/*) return 1 ;; "$root"/*) ;; *) return 1 ;; esac
  for file in "$dir/gitdir" "$dir/commondir"; do
    [ -f "$file" ] && [ ! -L "$file" ] || return 1
  done
  [ "$(cat "$dir/gitdir")" = "$link" ] || return 1
  up=$(cat "$dir/commondir") || return 1
  case $up in /*) ;; *) up=$dir/$up ;; esac
  [ "$(cd "$up" && pwd -P)" = "$common" ]
}
if tree_clone 2>/dev/null; then set -- "$@" --readable "$common"; fi
"#;

/// Exit code and stdout marker used by [`ShellExecutor::copy_program_checked`] when the
/// remote source is proven absent (as opposed to an unreadable path, copy failure, or
/// hashing error).
const ABSENT_EXIT: i32 = 44;
const ABSENT_MARK: &str = "hgl-ai-checks-absent:";

/// Outcome of copying the installed checks program over SSH.
pub(crate) enum CopyError {
    /// The remote source is proven absent with no live writer left behind.
    Absent(String),
    /// A transport, cancellation, copy, hashing, or lost-reply error.
    Host(HostError),
}

/// The sum that `sha256sum` printed of its input.
fn summed(out: &Out) -> Option<String> {
    let sum = out.stdout.split_whitespace().next()?;
    (out.ok && sum.len() == 64).then(|| sum.to_owned())
}

fn copy_result(from: &str, to: &str, out: &Out) -> Result<String, CopyError> {
    if let Some(sum) = summed(out) {
        return Ok(sum);
    }
    let why = format!("cannot copy {from} to {to}: {}", failure(out));
    let absent =
        out.code == Some(ABSENT_EXIT) && out.stdout.lines().any(|line| line == ABSENT_MARK);
    if absent {
        Err(CopyError::Absent(why))
    } else {
        Err(CopyError::Host(HostError::Failed(why)))
    }
}

impl ShellExecutor {
    fn health_command(&self, path: &str) -> String {
        let path = self.dialect.quote(path);
        match self.dialect {
            Dialect::PowerShell => format!("& {path} health --json\nexit $LASTEXITCODE"),
            Dialect::Posix => format!("{path} health --json"),
        }
    }

    /// Whether the program calls itself healthy, and its own answer on its health, which it
    /// gives in either case.
    fn health(&self, path: &str) -> Option<(bool, serde_json::Value)> {
        let out = self.exec(&self.health_command(path), SHORT).ok()?;
        Some((out.ok, serde_json::from_str(&out.stdout).ok()?))
    }

    /// What the program says its version is, also where a check of its health fails.
    /// Recorded under `roots` when the executor is recorded so a build stop cancels it and
    /// settles it before any caller removes `roots`.
    fn version_in(&self, path: &str, roots: &[String]) -> Result<Option<String>, HostError> {
        let command = self.health_command(path);
        let out = if self.recorded.is_some() {
            self.exec_recorded("checks", roots, &command, SHORT)?
        } else {
            let stop = crate::exec::build_stop().stop;
            let cmdline = self.dialect.command(&command).map_err(HostError::Failed)?;
            self.exec_raw(&cmdline, None, SHORT, None, Until::stop(&stop))?
        };
        Ok(serde_json::from_str::<serde_json::Value>(&out.stdout)
            .ok()
            .and_then(|v| v["version"].as_str().map(String::from)))
    }

    /// What the program at `path` (inside `dir`) says its version is, also where a check of
    /// its health fails. Propagates host reachability errors and build stops.
    pub(crate) fn version_at(&self, path: &str, dir: &str) -> Result<Option<String>, HostError> {
        match self.version_in(path, &[dir.to_owned()]) {
            Ok(version) => Ok(version),
            Err(e @ HostError::Unreachable(_)) => Err(e),
            Err(e) if crate::exec::build_stop().stop.is_cancelled() => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// What the program says its version is, also where a check of its health fails.
    pub(crate) fn version(&self, path: &str) -> Option<String> {
        self.version_in(path, &[]).ok().flatten()
    }

    pub(crate) fn check_commands(&self, tree: &str, checks: &str) -> anyhow::Result<()> {
        let mut failed = Vec::new();
        for (unit, path) in [
            ("tree", tree),
            ("checks", checks),
            ("cap", self.cap.as_str()),
        ] {
            let healthy = self.health(path).is_some_and(|(ok, v)| {
                ok && v["unit"] == unit
                    && v["version"].is_string()
                    && serde_json::from_value::<Vec<hgl_ai_kit::Check>>(v["checks"].clone())
                        .is_ok_and(|checks| !hgl_ai_kit::way::any_fail(&checks))
            });
            if !healthy {
                failed.push(unit);
            }
        }
        anyhow::ensure!(
            failed.is_empty(),
            "remote needs tree, checks and cap; health failed for {}",
            failed.join(", ")
        );
        anyhow::ensure!(
            self.dialect == Dialect::Posix && self.platform == Platform::Linux,
            "remote commands need a POSIX Linux builder"
        );
        Ok(())
    }

    // Leave stderr to cap. Set recipe variables only inside its child,
    // preserving the remote owner's process marker.
    /// `step` under cap, for at most `time`, in whole seconds rounded up.
    pub(super) fn capped_step(&self, ws: &Workspace, step: &StepSpec, time: Duration) -> String {
        let q = |s: &str| Dialect::Posix.quote(s);
        // Read the source, the clone that tree keeps for it, the pinned mirrors, the SDKs
        // and the checks program, as a local step does.
        let mut grants = format!(
            "src=$(cd {} && pwd -P) || exit 1\nset -- --readable \"$src\"\n",
            q(&ws.src)
        );
        grants.push_str(TREE_CLONE);
        let mut dirs: Vec<_> = self.sdk.values().map(|dir| q(dir)).collect();
        dirs.push(q(&ws.git_dependency_dir()));
        dirs.push(q(&format!("{}/{}", ws.tmp, crate::exec::JUDGE_DIR)));
        if let Some(checks) = &self.checks {
            let checks = q(checks);
            dirs.push(format!("\"$(dirname -- {checks})\""));
            dirs.push(format!("\"$(dirname -- \"$(readlink -f -- {checks})\")\""));
        }
        for dir in dirs {
            grants.push_str(&format!(
                "if [ -d {dir} ]; then set -- \"$@\" --readable \"$(cd {dir} && pwd -P)\"; fi\n"
            ));
        }
        let scratch = q(step.scratch.as_deref().unwrap_or(&ws.tmp));
        let mut command = format!(
            "{grants}exec {} {}B --profile build --time {}s --kill-after 5s --writable {} --writable {}",
            q(&self.cap),
            step.mem_bytes,
            time.as_millis().div_ceil(1000).max(1),
            q(&ws.build),
            scratch
        );
        if !step.address_limit {
            command.push_str(" --no-address-limit");
        }
        let mut child = format!(
            "exec 2>&1\ncd {} || exit 1\nexec /usr/bin/env -i PATH=\"$PATH\" HOME=\"$HOME\" {}",
            q(&format!("{}/{}", ws.src, step.cwd)),
            crate::exec::local::NO_GIT_CONFIG
        );
        for (key, value) in &step.env {
            child.push(' ');
            child.push_str(&q(&format!("{key}={value}")));
        }
        child.push_str(&format!(" TMPDIR={scratch} TMP={scratch} TEMP={scratch}"));
        child.push_str(" HGL_AI_RECORD=\"$HGL_AI_RECORD\" /bin/sh -c ");
        child.push_str(&q(&step.script));
        format!("{command} \"$@\" -- /bin/sh -c {}", q(&child))
    }

    /// A command of the installed program of `unit`, at `path`. Only one of tree writes.
    pub(crate) fn unit_command(
        &self,
        unit: &str,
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
        let writes = match unit {
            "tree" => std::slice::from_ref(&self.work_dir),
            _ => &[],
        };
        self.exec_recorded(unit, writes, &call, GIT_TIMEOUT)
    }

    /// `checks change` on each line of `requests`, in one remote command
    /// ([`crate::lane::CHECKS_EACH`]).
    pub(crate) fn checks_each(&self, checks: &str, requests: &str) -> Result<Out, HostError> {
        let checks = self.dialect.quote(checks);
        let script = format!("set -- {checks}\n{}", crate::lane::CHECKS_EACH);
        self.exec_fed("checks", &[], (&script, requests), GIT_TIMEOUT)
    }

    pub(crate) fn prepare_tree(&self, build: &str, tmp: &str) -> Result<(), HostError> {
        supported(self.platform).map_err(|e| HostError::Failed(e.to_string()))?;
        self.reachable()?;
        self.mkdirs(build)?;
        self.mkdirs(tmp)
    }
    /// Make the Cargo home `home` without the entries `left`, which earlier steps can have
    /// written. A link in place of the home or of a directory in it is removed, not followed.
    /// Where an entry cannot be removed, the whole home goes.
    pub(crate) fn renew_cargo_home(&self, home: &str, left: &[&str]) -> Result<(), HostError> {
        let gone = |path: &str| format!("(\n{}\n) || exit 1\n", self.dialect.remove(path));
        let real = |path: &str| {
            let p = self.dialect.quote(path);
            let gone = gone(path);
            format!("if [ -L {p} ] || {{ [ -e {p} ] && [ ! -d {p} ]; }}; then\n{gone}fi\n")
        };
        let mut script = real(home);
        for left in left {
            if let Some((below, _)) = left.rsplit_once('/') {
                script.push_str(&real(&format!("{home}/{below}")));
            }
            script.push_str(&gone(&format!("{home}/{left}")));
        }
        let whole = self.dialect.remove(home);
        let make = self.dialect.mkdirs(home);
        let script = format!("(\n{script}) || (\n{whole}\n) || exit 1\n{make}");
        let out = self.exec_recorded("remove", &[home.to_owned()], &script, FILE_TREE_TIMEOUT)?;
        match out.ok {
            true => Ok(()),
            false => Err(HostError::Failed(format!(
                "clearing the Cargo home {home}: {}",
                failure(&out)
            ))),
        }
    }
    /// Copy `from` to a temporary path on the remote, read its SHA-256 and health version
    /// from that copy, and remove the copy independently of any cancelled build stop.
    pub(crate) fn inspect_program(
        &self,
        from: &str,
    ) -> Result<(String, Option<String>), HostError> {
        let nonce =
            crate::exec::launch::new_nonce().map_err(|e| HostError::Failed(e.to_string()))?;
        let dir = format!("{}/checks-{nonce}", self.work_dir);
        let copy = format!("{dir}/hgl-ai-checks");
        let result = self
            .copy_program(from, &dir, "hgl-ai-checks")
            .and_then(|sum| Ok((sum, self.version_at(&copy, &dir)?)));
        self.clean_scratch(&dir, matches!(result, Err(HostError::Unreachable(_))));
        result
    }
    /// Copy the program `from` into `dir` as `name`, both on the remote. Returns the SHA-256
    /// of the copy.
    pub(crate) fn copy_program(
        &self,
        from: &str,
        dir: &str,
        name: &str,
    ) -> Result<String, HostError> {
        self.copy_program_checked(from, dir, name)
            .map_err(|e| match e {
                CopyError::Absent(why) => HostError::Failed(why),
                CopyError::Host(err) => err,
            })
    }

    /// Copy the program `from` into `dir` as `name`, distinguishing a proven absent source
    /// (session proven empty) from a host, copy, hashing, or lost-reply error.
    pub(crate) fn copy_program_checked(
        &self,
        from: &str,
        dir: &str,
        name: &str,
    ) -> Result<String, CopyError> {
        let to = format!("{dir}/{name}");
        let [source, parent, copy] = [from, dir, &to].map(|path| self.dialect.quote(path));
        let script = format!(
            "mkdir -p {parent} && rm -f -- {copy} || exit 1\n\
             cp -- {source} {copy}\n\
             rc=$?\n\
             if [ \"$rc\" -ne 0 ]; then\n\
               if [ \"$rc\" -lt 128 ] && [ ! -e {source} ] && [ ! -L {source} ]; then\n\
                 d=$(dirname -- {source})\n\
                 ok=1\n\
                 while [ ! -e \"$d\" ] && [ \"$d\" != / ] && [ \"$d\" != . ]; do\n\
                   if [ -L \"$d\" ]; then ok=0; break; fi\n\
                   p=$(dirname -- \"$d\")\n\
                   [ \"$p\" = \"$d\" ] && break\n\
                   d=$p\n\
                 done\n\
                 if [ \"$ok\" -eq 1 ] && [ -d \"$d\" ] && [ -x \"$d\" ]; then\n\
                   printf '%s\\n' '{ABSENT_MARK}'\n\
                   exit {ABSENT_EXIT}\n\
                 fi\n\
               fi\n\
               if [ \"$rc\" -eq {ABSENT_EXIT} ]; then exit 1; fi\n\
               exit \"$rc\"\n\
             fi\n\
             sha256sum < {copy} || exit 1"
        );
        let out = self
            .exec_recorded("checks", &[dir.to_owned()], &script, GIT_TIMEOUT)
            .map_err(CopyError::Host)?;
        copy_result(from, &to, &out)
    }
    pub(crate) fn upload_tree(&self, src: &Path, dest: &str) -> Result<(), HostError> {
        let stopped = self.transfer_stopped();
        if stopped() {
            return Err(HostError::Failed("ended".into()));
        }
        self.mkdirs(dest)?;
        let io = |e: std::io::Error| HostError::Failed(e.to_string());
        for entry in std::fs::read_dir(src).map_err(io)? {
            if stopped() {
                return Err(HostError::Failed("ended".into()));
            }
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
                self.copy_file(self.conn(), &entry.path(), &path)?;
            } else {
                return Err(HostError::Failed("invalid artifact type".into()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_result_treats_only_proven_absence_as_absent() {
        let digest = "a".repeat(64);
        let ok = Out {
            ok: true,
            code: Some(0),
            stdout: format!("{digest}  -\n"),
            stderr: String::new(),
        };
        assert_eq!(copy_result("from", "to", &ok).ok(), Some(digest));

        let sha_failed = Out {
            ok: false,
            code: Some(1),
            stdout: String::new(),
            stderr: "sha256sum: read error\n".into(),
        };
        assert!(matches!(
            copy_result("from", "to", &sha_failed),
            Err(CopyError::Host(_))
        ));

        let bad_digest = Out {
            ok: true,
            code: Some(0),
            stdout: "short\n".into(),
            stderr: String::new(),
        };
        assert!(matches!(
            copy_result("from", "to", &bad_digest),
            Err(CopyError::Host(_))
        ));

        let unmarked_exit = Out {
            ok: false,
            code: Some(ABSENT_EXIT),
            stdout: String::new(),
            stderr: "failed\n".into(),
        };
        assert!(matches!(
            copy_result("from", "to", &unmarked_exit),
            Err(CopyError::Host(_))
        ));

        let signaled = Out {
            ok: false,
            code: Some(137),
            stdout: format!("{ABSENT_MARK}\n"),
            stderr: String::new(),
        };
        assert!(matches!(
            copy_result("from", "to", &signaled),
            Err(CopyError::Host(_))
        ));

        let absent = Out {
            ok: false,
            code: Some(ABSENT_EXIT),
            stdout: format!("{ABSENT_MARK}\n"),
            stderr: "cp: cannot stat 'from': No such file or directory\n".into(),
        };
        assert!(matches!(
            copy_result("from", "to", &absent),
            Err(CopyError::Absent(_))
        ));
    }
}

crate::integration_items!("src_exec_ssh_tree.rs");
