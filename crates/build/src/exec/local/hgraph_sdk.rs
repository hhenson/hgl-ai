//! Only an active recipe can authorize a writer of a builder's SDK cache.
//! The job contributes a numeric tag from its checkout or compiler mirror.
//! Neither the job nor the release supplies any installer scripts.
mod cache;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::{Local, MacStepMode};
use crate::Recipe;
use crate::driver::{Options, SdkAuthority};
use crate::exec::{Cancel, Executor, ResourceWait as Wait, StepRun, Workspace};
use crate::request::hgraph_release as release;
pub(super) use cache::{Adoption, Cache};
use hgl_ai_proto::build::{HOST_OOM, Platform};

const MEM: u64 = 32 << 30;
const SCRIPT: &str = "scripts/provision-hgraph-sdk.sh";
const LOG: &str = "provision-hgraph-sdk.log";
const COMPILER: &str = "hgl-compiler";
const TAG_FILE_BYTES: u64 = 64 + 2; // Numeric release plus optional CRLF.

fn read_file(path: &Path, limit: u64) -> io::Result<String> {
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(io::Error::other("expected a small regular file"));
    }
    let mut text = String::new();
    file.take(limit).read_to_string(&mut text)?;
    Ok(text)
}

fn git(local: &Local, cwd: &str, args: &[&str]) -> Result<String, String> {
    match local.git(cwd, args) {
        Ok(out) if out.ok => Ok(out.stdout),
        _ => {
            let action = args
                .iter()
                .find(|arg| !arg.starts_with('-'))
                .copied()
                .unwrap_or("command");
            Err(format!("git {action} failed preparing the SDK inputs"))
        }
    }
}

fn readonly(path: &Path) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if meta.is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        for entry in path.read_dir()? {
            readonly(&entry?.path())?;
        }
    }
    fs::set_permissions(
        path,
        fs::Permissions::from_mode(meta.permissions().mode() & 0o555),
    )
}

struct Provision<'a> {
    local: &'a Local,
    ws: &'a Workspace,
    recipe: &'a Recipe,
    opts: &'a Options,
    cancel: &'a Cancel,
    pin: &'a crate::recipe::GitDependency,
    tree: &'a str,
    cache: Cache,
}

fn compiler_tag(local: &Local, mirror: &Path, cancel: &Cancel) -> io::Result<String> {
    let query = |args: &[&str], limit| {
        let cmd = local.git_command(mirror, args);
        local
            .launcher
            .start("git", &[mirror])?
            .capture_small_git(&cmd, limit, cancel)
    };
    // One NUL-terminated entry with mode, type, object ID, size and exact path.
    // A symlink also reports type blob, but would give us the link text.
    let entry = query(&["ls-tree", "-l", "-z", "HEAD", "--", "HGRAPH_TAG"], 128)?;
    let invalid = || io::Error::other("expected a regular HGRAPH_TAG blob");
    let metadata = entry.strip_suffix("\tHGRAPH_TAG\0").ok_or_else(invalid)?;
    let fields: Vec<_> = metadata.split_ascii_whitespace().collect();
    let ["100644" | "100755", "blob", oid, size] = fields.as_slice() else {
        return Err(invalid());
    };
    hgl_ai_proto::check_head(oid).map_err(|_| invalid())?;
    let size = size.parse::<u64>().map_err(|_| invalid())?;
    if size > TAG_FILE_BYTES {
        return Err(io::Error::other("HGRAPH_TAG blob is too large"));
    }
    // Read the inspected object even if HEAD moves between commands.
    let text = query(&["cat-file", "blob", oid], size)?;
    if text.len() as u64 != size {
        return Err(io::Error::other("HGRAPH_TAG blob size mismatch"));
    }
    Ok(text)
}

fn read_tag(
    local: &Local,
    ws: &Workspace,
    recipe: &Recipe,
    compiler: Option<&str>,
    cancel: &Cancel,
) -> Result<String, String> {
    // Before tag selectors, Core and Std read their staged compiler's tag.
    // The compiler recipe read its own checkout. This fallback is for reads
    // only: installing still requires an explicit selector on the active recipe.
    let source = recipe
        .env
        .get("HGL_HGRAPH_TAG_FILE")
        .map(String::as_str)
        .unwrap_or(if compiler.is_some() {
            "compiler:HGRAPH_TAG"
        } else {
            "HGRAPH_TAG"
        });
    let text = match source {
        "HGRAPH_TAG" => read_file(&Path::new(&ws.src).join("HGRAPH_TAG"), TAG_FILE_BYTES)
            .map_err(|e| format!("reading HGRAPH_TAG: {e}"))?,
        "compiler:HGRAPH_TAG" => compiler_tag(
            local,
            Path::new(compiler.ok_or("missing compiler mirror")?),
            cancel,
        )
        .map_err(|e| format!("reading compiler HGRAPH_TAG: {e}"))?,
        _ => return Err("invalid HGL_HGRAPH_TAG_FILE".into()),
    };
    let tag = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(&text);
    if !release(tag) {
        return Err("expected a numeric release in HGRAPH_TAG".into());
    }
    Ok(tag.to_owned())
}

impl Recipe {
    /// Installer inputs required both for retry placement and for a cache write.
    /// Only the active recipe may supply them.
    pub(crate) fn hgraph_installer(&self) -> Result<(&crate::recipe::GitDependency, &str), String> {
        match self.env.get("HGL_HGRAPH_TAG_FILE").map(String::as_str) {
            Some("HGRAPH_TAG" | "compiler:HGRAPH_TAG") => {}
            Some(_) => return Err("invalid HGL_HGRAPH_TAG_FILE".into()),
            None => return Err("missing HGL_HGRAPH_TAG_FILE in the active recipe".into()),
        }
        let pin = self
            .git_dependencies
            .iter()
            .find(|dep| dep.name == "compiler")
            .ok_or("missing compiler pin")?;
        if pin.repo != COMPILER {
            return Err(format!("expected installer repository {COMPILER}"));
        }
        let tree = self
            .env
            .get("HGL_HGRAPH_SCRIPTS_TREE")
            .ok_or("missing scripts tree pin")?;
        hgl_ai_proto::check_head(tree).map_err(|_| "invalid scripts tree pin")?;
        self.hgraph_repo().ok_or("missing HGL_HGRAPH_REPO")?;
        if !self.sources.iter().any(|s| s.name == "date") {
            return Err("no date source pin".into());
        }
        Ok((pin, tree))
    }
}

pub(super) fn ensure(
    local: &Local,
    ws: &Workspace,
    recipe: &Recipe,
    opts: &Options,
    compiler: Option<&str>,
    cancel: &Cancel,
) -> Result<Option<(String, String)>, String> {
    let Some(cache) = Cache::configured(local) else {
        // The step's needs check names the missing prefix for rerouting.
        if local.sdk("hgraph-sdks").is_some() {
            return Err(crate::request::missing_sdk_reason("hgraph-deps"));
        }
        return Ok(None);
    };
    let active = match &opts.sdk_authority {
        SdkAuthority::ReadOnly => None,
        SdkAuthority::Current => Some(recipe),
        SdkAuthority::Active(active) => Some(active.as_ref()),
    };
    // The active recipe names the file, but the compiler mirror must always
    // belong to the job: it is the compiler whose runtime will load this SDK.
    let tag = read_tag(local, ws, active.unwrap_or(recipe), compiler, cancel)?;
    if let Some(mut sdk) = cache.inspect() {
        if let Some(commit) = sdk.commits.remove(&tag) {
            return Ok(Some((tag, commit)));
        }
        if !sdk.can_provision {
            return Err(crate::request::missing_tag_reason(&tag));
        }
    } else if matches!(cache.validate_layout(), Ok(false)) {
        // The last tag may have been damaged since the heartbeat.
        return Err(crate::request::missing_tag_reason(&tag));
    }
    let recipe = active.ok_or_else(|| {
        format!("no marked SDK for {tag} and no active recipe authorizes installation")
    })?;
    let (pin, tree) = recipe.hgraph_installer()?;
    let tag = tag.as_str();
    let job = Provision {
        local,
        ws,
        recipe,
        opts,
        cancel,
        pin,
        tree,
        cache,
    };
    job.cache.install(tag, cancel, |stage, create, wait| {
        let scratch = tempfile::tempdir_in(&ws.tmp).map_err(|e| e.to_string())?;
        let src = scratch.path().canonicalize().map_err(|e| e.to_string())?;
        let result = job.run(stage, &src, tag, create, wait);
        let cleaned = super::remove_dir(&scratch.keep());
        let commit = result?;
        cleaned.map_err(|e| format!("cleaning SDK inputs: {e:?}"))?;
        Ok(commit)
    })?;
    let commit = job
        .cache
        .inventory()
        .and_then(|mut m| m.remove(tag))
        .ok_or("missing SDK marker")?;
    Ok(Some((tag.to_owned(), commit)))
}

impl Provision<'_> {
    /// Fetch into a private bare repository. Export just the requested tree
    /// to a separate directory, without a .git, remote or transport settings.
    fn export(
        &self,
        src: &Path,
        repo: &str,
        reference: &str,
        compiler: bool,
        wait: &Wait,
    ) -> Result<String, String> {
        wait.check()?;
        let name = if compiler { "installer" } else { "release" };
        let bare = src.join(format!("{name}.git"));
        let out = src.join(name);
        for dir in [&bare, &out] {
            fs::create_dir(dir).map_err(|e| e.to_string())?;
        }
        let url = self
            .opts
            .git_urls
            .get(repo)
            .ok_or("missing configured clone URL")?;
        let run = |args: &[&str]| git(self.local, &bare.to_string_lossy(), args);
        run(&["init", "--bare", "--quiet", "--template="])?;
        let spec = format!("{reference}:refs/heads/input");
        let mut args = vec![
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
        ];
        // Main's history proves the recipe commit was merged. The release
        // needs only the tag's peeled commit (including annotated tags).
        let tagged = format!("{reference}:{reference}");
        if !compiler {
            args.push("--depth=1");
        }
        args.extend(["--", url, if compiler { &spec } else { &tagged }]);
        let fetch = self.local.git_command(&bare, &args);
        let remaining = wait.remaining()?;
        let launch = self
            .local
            .launcher
            .start("git", &[&bare])
            .map_err(|e| e.to_string())?;
        let result = launch.fetch_git(&fetch, remaining, self.cancel);
        wait.check()?;
        if result.stopped
            || result.exit != Some(0)
            || result.limit.is_some()
            || result.error.is_some()
        {
            return Err(format!(
                "git fetch failed preparing the SDK inputs from {repo} {reference}"
            ));
        }
        let rev = if compiler {
            let pin = &self.pin.rev;
            run(&["merge-base", "--is-ancestor", pin, "refs/heads/input"])
                .map_err(|_| format!("compiler pin {pin} is not on main"))?;
            let actual = run(&["rev-parse", "--verify", &format!("{pin}:scripts")])?;
            if actual.trim() != self.tree {
                return Err(format!(
                    "compiler scripts tree mismatch: expected {}, found {}",
                    self.tree,
                    actual.trim()
                ));
            }
            pin.clone()
        } else {
            run(&["rev-parse", "--verify", &format!("{reference}^{{commit}}")])?
                .trim()
                .to_owned()
        };
        hgl_ai_proto::check_head(&rev).map_err(|_| "invalid release commit")?;
        let work = format!("--work-tree={}", out.display());
        run(&[
            &work,
            "checkout",
            "--quiet",
            &rev,
            "--",
            if compiler { "scripts" } else { "." },
        ])?;
        if compiler {
            for file in [
                SCRIPT,
                "scripts/hgraph-dependencies.sh",
                "scripts/gather-dsyms.sh",
                "scripts/keep-lto-objects.sh",
            ] {
                if !out.join(file).symlink_metadata().is_ok_and(|m| m.is_file()) {
                    return Err(format!("missing or linked installer input {file}"));
                }
            }
        }
        readonly(&out).map_err(|e| format!("protecting {name}: {e}"))?;
        Ok(rev)
    }

    fn date_source(&self, profiled: bool) -> Result<PathBuf, String> {
        let date = self
            .recipe
            .sources
            .iter()
            .find(|s| s.name == "date")
            .ok_or("no date source pin")?;
        let sources = std::slice::from_ref(date);
        let logs = &self.opts.log_dir;
        let local = self.local;
        let staged = if profiled {
            local.profiled_sources(&local.fetch_layout()?, sources, logs, self.cancel)?
        } else {
            local.plain_sources(self.ws, sources, logs, self.cancel)?
        };
        let (_, date) = staged.first().ok_or("date source was not staged")?;
        // The installer checks the version. Keep the archive pin in the recipe.
        let mut entries = fs::read_dir(date).map_err(|e| e.to_string())?;
        match (entries.next(), entries.next()) {
            (Some(Ok(dir)), None) if dir.file_type().is_ok_and(|t| t.is_dir()) => Ok(dir.path()),
            _ => Err("expected one top-level directory in the date archive".into()),
        }
    }

    fn run(
        &self,
        stage: &Path,
        src: &Path,
        tag: &str,
        create: bool,
        wait: &Wait,
    ) -> Result<String, String> {
        let local = self.local;
        self.export(src, COMPILER, "refs/heads/main", true, wait)?;
        let repo = self.recipe.hgraph_repo().ok_or("missing HGL_HGRAPH_REPO")?;
        let commit = self.export(src, repo, &format!("refs/tags/{tag}"), false, wait)?;
        let profiled = local.platform == Platform::Macos
            && local.mac_mode(self.ws).map_err(|e| e.to_string())? == MacStepMode::MultiUser;
        let date = self.date_source(profiled)?;
        let reservation = self
            .opts
            .admission
            .as_ref()
            .map(|a| a.provision(MEM, wait))
            .transpose()?;
        let jobs = reservation.as_ref().map_or(4, |r| r.1);
        let deps = &self.cache.deps;
        let home = stage.join("home");
        fs::create_dir(&home).map_err(|e| e.to_string())?;
        let mut env = if local.platform == Platform::Macos {
            hgl_ai_seatbelt::fetch_env::base(stage)
        } else {
            vec![
                ("HOME", home.into_os_string()),
                ("TMPDIR", stage.as_os_str().to_owned()),
            ]
        };
        env.extend([
            ("HGL_HGRAPH_SOURCE", src.join("release").into_os_string()),
            ("HGL_HGRAPH_COMMIT", commit.clone().into()),
            ("HGL_HGRAPH_DEPS", deps.as_os_str().to_owned()),
            ("HGL_HGRAPH_DATE_SOURCE", date.as_os_str().to_owned()),
            ("HGL_BUILD_JOBS", jobs.to_string().into()),
            // A nonempty launcher keeps CMake from discovering host caches.
            ("CMAKE_CXX_COMPILER_LAUNCHER", "/usr/bin/env".into()),
        ]);
        if local.platform == Platform::Linux {
            env.push(("CXX", "g++-15".into()));
            env.push(("LD_LIBRARY_PATH", deps.join("lib").into_os_string()));
        } else {
            env.push(("CXX", "clang++".into()));
            env.push(("MACOSX_DEPLOYMENT_TARGET", "26.0".into()));
            // A combined compile/link makes Apple clang put intermediate
            // objects in the account's shared Darwin temp tree. Identify
            // compilers with a compile-only invocation in CMake's build tree.
            let toolchain = stage.join("compiler-id.cmake");
            fs::write(
                &toolchain,
                "set(CMAKE_C_COMPILER_ID_FLAGS_ALWAYS -c)\nset(CMAKE_CXX_COMPILER_ID_FLAGS_ALWAYS -c)\n",
            ).map_err(|e| format!("writing SDK compiler settings: {e}"))?;
            env.push(("CMAKE_TOOLCHAIN_FILE", toolchain.into_os_string()));
            // Nested projects such as CheckIPOSupported need the same
            // per-output LTO directory as the installer's top-level links.
            env.push((
                "CMAKE_CXX_LINKER_LAUNCHER",
                src.join("installer/scripts/keep-lto-objects.sh")
                    .into_os_string(),
            ));
        }
        let mut cmd = hgl_ai_seatbelt::fetch_env::command(Path::new("/bin/bash"), stage, &env);
        cmd.arg(src.join("installer").join(SCRIPT))
            .arg(tag)
            .arg(stage.join("sdk"));
        let mut roots = vec![stage];
        if create {
            roots.push(deps);
        }
        let cap = hgl_ai_cap::CapSpec::new(MEM).with_time(crate::driver::SDK_BUILD);
        let result = (|| -> io::Result<_> {
            let mut recorded = local.launcher.start("step", &roots)?;
            if reservation.as_ref().is_some_and(|r| r.2) {
                recorded.limit_slice(&cap)?;
            }
            let mut cmd = recorded.tag(&cmd);
            let profile = if profiled {
                let mut p = hgl_ai_seatbelt::sdk_launch(stage, create)?;
                for path in [src.join("release"), src.join("installer"), date] {
                    p.grant(&path, false)?;
                }
                if create {
                    p.grant_prepared_scratch(deps)?;
                } else {
                    p.grant(deps, false)?;
                }
                cmd = p.wrap(&cmd)?;
                Some(p)
            } else {
                None
            };
            let run = recorded.run_piped(&cmd, cap, &self.opts.log_dir.join(LOG), self.cancel);
            if let Some(p) = profile {
                p.keep_scratch();
            }
            Ok(run)
        })()
        .map_err(|e| format!("starting installer: {e}"))?;
        if result.stopped || self.cancel.is_cancelled() {
            return Err("stopped".into());
        }
        installer_result(tag, commit, result)
    }
}

fn installer_result(tag: &str, commit: String, result: StepRun) -> Result<String, String> {
    if result.error.as_deref() == Some(HOST_OOM) {
        return Err(HOST_OOM.into());
    }
    if result.exit != Some(0) || result.limit.is_some() || result.error.is_some() {
        return Err(format!("provisioning {tag} failed (log {LOG})"));
    }
    Ok(commit)
}
