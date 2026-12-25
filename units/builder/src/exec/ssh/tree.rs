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

impl ShellExecutor {
    pub(crate) fn check_commands(&self, tree: &str, checks: &str) -> anyhow::Result<()> {
        let mut failed = Vec::new();
        for (unit, path) in [
            ("tree", tree),
            ("checks", checks),
            ("cap", self.cap.as_str()),
        ] {
            let path = self.dialect.quote(path);
            let command = match self.dialect {
                Dialect::PowerShell => format!("& {path} health --json\nexit $LASTEXITCODE"),
                Dialect::Posix => format!("{path} health --json"),
            };
            let healthy = self.exec(&command, SHORT).is_ok_and(|out| {
                out.ok
                    && serde_json::from_str::<serde_json::Value>(&out.stdout).is_ok_and(|v| {
                        v["unit"] == unit
                            && v["version"].is_string()
                            && serde_json::from_value::<Vec<hgl_ai_kit::Check>>(v["checks"].clone())
                                .is_ok_and(|checks| !hgl_ai_kit::way::any_fail(&checks))
                    })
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
        let mut command = format!(
            "{grants}exec {} {}B --profile build --time {}s --kill-after 5s --writable {} --writable {}",
            q(&self.cap),
            step.mem_bytes,
            time.as_millis().div_ceil(1000).max(1),
            q(&ws.build),
            q(step.scratch.as_deref().unwrap_or(&ws.tmp))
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
    /// Of a file on the remote.
    pub(crate) fn sha256(&self, path: &str) -> Result<String, HostError> {
        let out = self.exec(&format!("sha256sum < {}", self.dialect.quote(path)), SHORT)?;
        match out.stdout.split_whitespace().next() {
            Some(sum) if out.ok && sum.len() == 64 => Ok(sum.to_owned()),
            _ => Err(HostError::Failed(format!("cannot read {path}"))),
        }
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
                self.copy_file(self.conn(), &entry.path(), &path)?;
            } else {
                return Err(HostError::Failed("invalid artifact type".into()));
            }
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn remote_requires_healthy_commands_and_runs_checks_through_cap_in_the_given_tree() {
    use serde_json::{Value, json};
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("remote root");
    let proxy = tmp.path().join("proxy");
    fs::create_dir_all(&remote).unwrap();
    fs::create_dir_all(&proxy).unwrap();
    let support = Path::new("tests/support").canonicalize().unwrap();
    let program = |name: &str| {
        let path = remote.join(name);
        std::os::unix::fs::symlink(support.join(name), &path).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let tree = program("tree");
    let checks = program("checks");
    let cap = program("cap");
    let root = remote.to_str().unwrap();
    let conn = Conn::direct(
        "host-a",
        root,
        support.join("fake-ssh"),
        &proxy,
        Dialect::Posix,
    )
    .unwrap();
    assert!(conn.check());
    let ssh = Ssh::new(
        Platform::Linux,
        Dialect::Posix,
        root,
        Default::default(),
        conn,
    )
    .with_cap(&cap);
    let missing = ssh.check_commands(&tree, "/missing/checks").unwrap_err();
    assert!(missing.to_string().ends_with("failed for checks"));
    ssh.check_commands(&tree, &checks).unwrap();
    let sum = sha2::Digest::finalize(<sha2::Sha256 as sha2::Digest>::new_with_prefix(
        fs::read(&checks).unwrap(),
    ));
    assert_eq!(ssh.sha256(&checks).unwrap(), hex::encode(sum));
    assert!(ssh.sha256("/missing/checks").is_err());

    let id = "20261218-163500-4c2a25";
    let key = "host-a=demo=31=gate";
    let request = json!({"user":{"kind":"build","build":id},"task":{"repo":"demo","issue":31},
        "purpose":"gate","merge":{"head":"1".repeat(40),"base":"2".repeat(40)}});
    let dir = remote.join("demo-gate");
    // Tree's layout: a linked worktree of the shared clone.
    let clone = remote.join("clones/demo");
    fs::create_dir_all(&clone).unwrap();
    let git = crate::integration::git;
    git(&clone, &["init", "--quiet", "--bare"]);
    let empty = git(&clone, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let commit = git(&clone, &["commit-tree", "-m", "empty", &empty]);
    let src = dir.join("src");
    let add = ["worktree", "add", "--quiet", "--detach"];
    git(
        &clone,
        &[&add[..], &[src.to_str().unwrap(), &commit]].concat(),
    );
    let grants = remote.join("cap.grants");
    let ssh = ssh.with_checks(&checks);
    fs::write(&grants, "").unwrap();
    fs::write(
        remote.join("response.json"),
        json!({"key":key,"dir":dir}).to_string(),
    )
    .unwrap();
    let result = ssh
        .unit_command("tree", &tree, "copy", &[], Some(&request))
        .unwrap();
    assert!(result.ok, "{}", result.stderr);
    let result: Value = serde_json::from_str(&result.stdout).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(remote.join("copy.json")).unwrap()).unwrap(),
        request
    );
    let place = result["dir"].as_str().unwrap();
    let ws = Workspace {
        src: format!("{place}/src"),
        tmp: format!("{place}/tmp/{id}"),
        build: format!("{place}/build"),
        job: Some(place.into()),
        clone: None,
        base_sha: None,
        slot: true,
    };
    ssh.prepare_tree(&ws.build, &ws.tmp).unwrap();
    // What a step left in the Cargo home goes, and no link of it is followed.
    let (home, kept) = (dir.join("build/cargo-home"), remote.join("kept"));
    let renew = || {
        let left = ["config.toml", "bin", "registry/src"];
        ssh.renew_cargo_home(home.to_str().unwrap(), &left).unwrap();
        assert!(kept.join("src/own").exists());
        assert!(home.symlink_metadata().unwrap().is_dir());
    };
    fs::create_dir_all(kept.join("src")).unwrap();
    fs::write(kept.join("src/own"), "").unwrap();
    std::os::unix::fs::symlink(&kept, &home).unwrap();
    renew();
    std::os::unix::fs::symlink(&kept, home.join("registry")).unwrap();
    fs::create_dir(home.join("bin")).unwrap();
    fs::write(home.join("config.toml"), "").unwrap();
    renew();
    assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
    fs::create_dir_all(home.join("registry/cache")).unwrap();
    std::os::unix::fs::symlink(kept.join("src"), home.join("registry/src")).unwrap();
    renew();
    assert_eq!(fs::read_dir(home.join("registry")).unwrap().count(), 1);
    let log = proxy.join("step.log");
    let step = StepSpec {
        name: "checks-units".into(),
        script: format!(
            "echo '{{\"cap\":\"result\"}}' >&2\n{} units",
            Dialect::Posix.quote(&checks)
        ),
        cwd: ".".into(),
        env: crate::driver::build_env(id, &ws),
        scratch: Some(ws.tmp.clone()),
        time: Duration::from_secs(60),
        mem_bytes: 1 << 30,
        address_limit: false,
        pooled: false,
        macos_debug: false,
        cargo: None,
        track_profile: false,
        cxx_seed: None,
        limit_slice: false,
        slice: None,
    };
    let run = ssh.run_step(&ws, &step, &log, &Cancel::default());
    assert_eq!(
        run.exit,
        Some(0),
        "{run:?} {}",
        fs::read_to_string(&log).unwrap()
    );
    assert_eq!(run.cap, Some(step.mem_bytes));
    assert_eq!(
        fs::read_to_string(dir.join("build/checked")).unwrap(),
        "units\n"
    );
    let programs = format!(
        "{}\n{}\n",
        remote.canonicalize().unwrap().display(),
        support.display()
    );
    let clone = clone.canonicalize().unwrap();
    let src = src.canonicalize().unwrap();
    assert_eq!(
        fs::read_to_string(&grants).unwrap(),
        format!("{}\n{}\n{programs}", src.display(), clone.display())
    );
    // Only tree's clone, with a registration that names this checkout, is granted.
    let pointer = src.join(".git");
    let own = fs::read_to_string(&pointer).unwrap();
    let registration = PathBuf::from(own.trim_end().strip_prefix("gitdir: ").unwrap());
    let other = remote.join("other");
    let foreign = remote.join("clones/foreign");
    for repo in [&other, &foreign] {
        fs::create_dir(repo).unwrap();
        git(repo, &["init", "--quiet", "--bare"]);
    }
    let empty = git(&foreign, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let commit = git(&foreign, &["commit-tree", "-m", "empty", &empty]);
    let theirs = remote.join("foreign-gate/src");
    git(
        &foreign,
        &[&add[..], &[theirs.to_str().unwrap(), &commit]].concat(),
    );
    let theirs = fs::read_to_string(theirs.join(".git")).unwrap();
    let granted = |what: &str| {
        fs::write(&grants, "").unwrap();
        let run = ssh.run_step(&ws, &step, &log, &Cancel::default());
        assert_eq!(run.exit, Some(0), "{what}: {run:?}");
        let text = fs::read_to_string(&grants).unwrap();
        let rest = text.strip_prefix(&format!("{}\n", src.display())).unwrap();
        rest.strip_suffix(&programs).unwrap().to_owned()
    };
    for (what, text) in [
        (
            "another repository",
            format!("gitdir: {}\n", other.display()),
        ),
        ("another clone", format!("gitdir: {}\n", foreign.display())),
        ("another clone's checkout", theirs),
        ("no pointer", String::new()),
    ] {
        fs::write(&pointer, text).unwrap();
        assert_eq!(granted(what), "", "{what}");
    }
    fs::write(&pointer, &own).unwrap();
    for (name, text) in [
        ("gitdir", format!("{}\n", dir.join("moved/.git").display())),
        ("commondir", format!("{}\n", foreign.display())),
    ] {
        let file = registration.join(name);
        let saved = fs::read(&file).unwrap();
        fs::write(&file, text).unwrap();
        assert_eq!(granted(name), "", "{name}");
        fs::write(&file, saved).unwrap();
    }
    assert_eq!(granted("restored"), format!("{}\n", clone.display()));
    let commands = fs::read_to_string(remote.join("log")).unwrap();
    assert!(commands.contains("--profile build") && commands.contains("--no-address-limit"));
    assert!(!commands.contains(proxy.to_str().unwrap()));
    ssh.cleanup(&ws).unwrap();
    assert!(dir.join("src").exists() && !Path::new(&ws.tmp).exists());
}
