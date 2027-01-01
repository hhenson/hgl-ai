//! Only an active recipe can authorize a writer of a builder's SDK cache.
//! The job contributes a numeric tag from its checkout or compiler mirror.
//! Neither the job nor the release supplies any installer scripts.
mod cache;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::{Local, MacStepMode};
use crate::Recipe;
use crate::build::{AdmissionWait, HOST_OOM, Platform};
use crate::driver::{Options, SdkAuthority};
use crate::exec::{Cancel, Executor, Out, ResourceWait as Wait, StepRun, Workspace};
use crate::request::hgraph_release as release;
pub(super) use cache::{Adoption, Cache};

const MEM: u64 = 32 << 30;
const SCRIPT: &str = "scripts/provision-hgraph-sdk.sh";
const LOG: &str = "provision-hgraph-sdk.log";
const DEPS_LOG: &str = "provision-hgraph-deps.log";
const COMPILER: &str = "hgl-compiler";
/// The most bytes of Git's own words in a reason. A published one keeps its first 300
/// characters, and the cause is at the end.
const SAID: usize = 180;
const TAG_FILE_BYTES: u64 = 64 + 2; // Numeric release plus optional CRLF.

// The installer makes the dependencies only where their prefix is absent, and cap grants
// only a directory that exists. So the installer gets an absent path in the stage, and
// this in place of micromamba: it fills the granted prefix and ends the installer.
const FILL: &str = r#"#!/bin/bash
args=()
for arg do
  if [ "$arg" = "$HGL_AI_DEPS_ABSENT" ]; then arg=$HGL_AI_DEPS; fi
  args+=("$arg")
done
"${0%/*}/micromamba" "${args[@]}" || exit
: > "$HGL_AI_DEPS_FILLED"
echo 'hgl-ai: the dependencies are made, the SDK is built next'
exit 1
"#;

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

fn git_text<E>(args: &[&str], out: Result<Out, E>) -> Result<String, String> {
    match out {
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

/// Why the fetch of `what` from `url` gave no inputs, with the end of what Git `said`.
/// `None`: it did.
fn fetch_failure(what: &str, url: &str, run: &StepRun, said: &str) -> Option<String> {
    let code = run.exit.map(|code| format!(" (exit {code})"));
    let code = code.unwrap_or_default();
    let how = if run.stopped {
        format!("was stopped{code}")
    } else if let Some(limit) = run.limit {
        format!("reached its {limit} limit{code}")
    } else if let Some(e) = &run.error {
        match run.launched {
            None => format!("could not start{code}: {e}"),
            Some(_) => format!("was lost{code}: {e}"),
        }
    } else {
        match run.exit {
            Some(0) => return None,
            Some(code) => format!("failed with exit {code}"),
            None => "ended without an exit code".into(),
        }
    };
    // Git can name the address. A login in it need not have the shape of a credential.
    let login = url
        .split_once("://")
        .and_then(|(_, rest)| rest.split('/').next()?.rsplit_once('@'))
        .map(|(login, _)| format!("{login}@"));
    let mut said = said.replace(url, "the clone URL");
    if let Some(login) = login {
        said = said.replace(&login, "[redacted]@");
    }
    let said = crate::redact::redact(&said);
    // Its last lines, as many as fit.
    let mut last: Vec<&str> = Vec::new();
    let mut size = 0;
    for line in said.lines().rev().map(str::trim).filter(|l| !l.is_empty()) {
        size += line.len() + 2;
        if size > SAID && !last.is_empty() {
            break;
        }
        last.push(line);
    }
    last.reverse();
    // The cause is at the end, also of one long line. No secret is left to cut in two.
    let mut said = crate::redact::escape(&last.join("; "));
    if said.len() > SAID {
        let mut from = said.len() - (SAID - "…".len());
        while !said.is_char_boundary(from) {
            from += 1;
        }
        said = format!("…{}", &said[from..]);
    }
    let said = if said.is_empty() {
        said
    } else {
        format!(": {said}")
    };
    Some(format!("git fetch of {what} {how}{said}"))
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

fn micromamba() -> Option<PathBuf> {
    #[cfg(all(test, feature = "integration"))]
    return Path::new("tests/support/micromamba").canonicalize().ok();
    #[cfg(not(all(test, feature = "integration")))]
    super::find_on_path("micromamba")
}

/// What fills a first dependency prefix, in a directory that the installer only reads.
/// The service account's home, where micromamba can be, is closed to a fetch.
fn fill_tools(src: &Path) -> Result<PathBuf, String> {
    let micromamba = micromamba().ok_or("the first SDK needs micromamba on PATH")?;
    let dir = src.join("tools");
    (|| {
        fs::create_dir(&dir)?;
        fs::copy(micromamba, dir.join("micromamba"))?;
        let fill = dir.join("fill");
        fs::write(&fill, FILL)?;
        fs::set_permissions(fill, fs::Permissions::from_mode(0o755))?;
        readonly(&dir)
    })()
    .map_err(|e: io::Error| format!("preparing micromamba: {e}"))?;
    Ok(dir)
}

// The standalone driver has no lane to supply a site-clamped ceiling.
fn standalone_jobs(available: io::Result<std::num::NonZeroUsize>) -> usize {
    let jobs = crate::driver::figures::Rules::of(0).jobs;
    available.map_or(jobs, |n| jobs.min(n.get()))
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
            .start("git", &[mirror], &[])?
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
    crate::check_head(oid).map_err(|_| invalid())?;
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

pub(super) fn ensure(
    local: &Local,
    ws: &Workspace,
    recipe: &Recipe,
    opts: &Options,
    compiler: Option<&str>,
    cancel: &Cancel,
    waiting: &mut dyn FnMut(Option<AdmissionWait>),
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
    // Before `inspect`, which then offers one again that was damaged and is repaired.
    let whole = cache.whole(&tag);
    if let Some(mut sdk) = cache.inspect() {
        if let Some(commit) = sdk.commits.remove(&tag)
            && whole
        {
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
    if !recipe.env.contains_key("HGL_HGRAPH_TAG_FILE") {
        return Err("missing HGL_HGRAPH_TAG_FILE in the active recipe".into());
    }
    let pin = recipe
        .git_dependencies
        .iter()
        .find(|dep| dep.name == "compiler")
        .ok_or("missing compiler pin")?;
    if pin.repo != COMPILER {
        return Err(format!("expected installer repository {COMPILER}"));
    }
    let tree = recipe
        .env
        .get("HGL_HGRAPH_SCRIPTS_TREE")
        .ok_or("missing scripts tree pin")?;
    crate::check_head(tree).map_err(|_| "invalid scripts tree pin")?;
    let tag = tag.as_str();
    recipe.hgraph_repo().ok_or("missing HGL_HGRAPH_REPO")?;
    if !recipe.sources.iter().any(|s| s.name == "date") {
        return Err("no date source pin".into());
    }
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
        let result = job.run(stage, &src, tag, create, wait, waiting);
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
        // The checkout below writes its export beside the repository.
        let run = |args: &[&str]| {
            let cmd = self.local.git_command(&bare, args);
            let launch = self.local.launcher.start("git", &[&bare, &out], &[]);
            git_text(args, launch.and_then(|l| l.capture(&cmd)).map(Out::from))
        };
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
        let (result, said) = match self.local.launcher.start("git", &[&bare], &[]) {
            Ok(launch) => launch.fetch_git(&fetch, remaining, self.cancel),
            Err(e) => {
                let error = Some(e.to_string());
                let run = StepRun {
                    error,
                    ..Default::default()
                };
                (run, String::new())
            }
        };
        if self.cancel.is_cancelled() {
            return Err("stopped".into());
        }
        if result.error.as_deref() == Some(HOST_OOM) {
            return Err(HOST_OOM.into());
        }
        let what = format!("the SDK inputs from {repo} {reference}");
        if let Some(why) = fetch_failure(&what, url, &result, &said) {
            return Err(why);
        }
        wait.check()?;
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
        crate::check_head(&rev).map_err(|_| "invalid release commit")?;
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
            local.profiled_sources(self.ws, &local.fetch_layout()?, sources, logs, self.cancel)?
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
        waiting: &mut dyn FnMut(Option<AdmissionWait>),
    ) -> Result<String, String> {
        let local = self.local;
        let tools = create.then(|| fill_tools(src)).transpose()?;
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
            .map(|a| a.provision(MEM, wait, waiting))
            .transpose()?;
        let jobs = reservation
            .as_ref()
            .map(|r| r.1)
            .or(self.opts.serial_sdk_jobs)
            .unwrap_or_else(|| standalone_jobs(std::thread::available_parallelism()));
        let deps = &self.cache.deps;
        let home = stage.join("home");
        fs::create_dir(&home).map_err(|e| e.to_string())?;
        let mut env = if local.platform == Platform::Macos {
            crate::cache::fetch_env::base(stage)
        } else {
            vec![
                ("HOME", home.into_os_string()),
                ("TMPDIR", stage.as_os_str().to_owned()),
            ]
        };
        env.extend([
            ("HGL_HGRAPH_SOURCE", src.join("release").into_os_string()),
            ("HGL_HGRAPH_COMMIT", commit.clone().into()),
            ("HGL_HGRAPH_DATE_SOURCE", date.as_os_str().to_owned()),
            ("HGL_BUILD_JOBS", jobs.to_string().into()),
            // A nonempty launcher keeps CMake from discovering host caches.
            ("CMAKE_CXX_COMPILER_LAUNCHER", "/usr/bin/env".into()),
        ]);
        if local.platform == Platform::Linux {
            env.push(("CXX", "g++-15".into()));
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
        let (release, installer) = (src.join("release"), src.join("installer"));
        let started = Instant::now();
        // Both runs share the time and the memory of one installation.
        let run = |what,
                   more: Vec<(&'static str, OsString)>,
                   writable: &[&Path],
                   readable: &[&Path],
                   log| {
            let env = [env.as_slice(), &more].concat();
            let mut cmd = crate::cache::fetch_env::command(Path::new("/bin/bash"), stage, &env);
            cmd.arg(installer.join(SCRIPT))
                .arg(tag)
                .arg(stage.join("sdk"));
            let time = crate::driver::SDK_BUILD.saturating_sub(started.elapsed());
            // With a permit the pool holds the memory, and cap asks the host for none.
            let cap = crate::cap::CapSpec::new(MEM)
                .with_time(time)
                .with_pooled(reservation.is_some());
            let result = local
                .launcher
                .start(what, writable, readable)
                .map(|mut launch| {
                    // As for a step, the pool then charges what it holds.
                    launch.admitted(reservation.as_ref().map(|r| r.0.registration()));
                    launch.run_piped(&cmd, cap, &self.opts.log_dir.join(log), self.cancel)
                })
                .map_err(|e| format!("starting installer: {e}"))?;
            if result.stopped || self.cancel.is_cancelled() {
                return Err("stopped".to_owned());
            }
            Ok(result)
        };
        if let Some(tools) = &tools {
            fs::create_dir(deps).map_err(|e| format!("making the dependency prefix: {e}"))?;
            let (absent, filled) = (stage.join("deps"), stage.join("filled"));
            let more = vec![
                ("HGL_HGRAPH_DEPS", absent.clone().into_os_string()),
                ("MAMBA_EXE", tools.join("fill").into_os_string()),
                ("HGL_AI_DEPS_ABSENT", absent.into_os_string()),
                ("HGL_AI_DEPS", deps.as_os_str().to_owned()),
                ("HGL_AI_DEPS_FILLED", filled.clone().into_os_string()),
            ];
            let readable = [installer.as_path(), tools];
            let result = run("fetch", more, &[stage, deps], &readable, DEPS_LOG)?;
            if result.error.as_deref() == Some(HOST_OOM) {
                return Err(HOST_OOM.into());
            }
            if result.limit.is_some() || result.error.is_some() || !filled.is_file() {
                return Err(format!(
                    "making the dependencies of {tag} failed (log {DEPS_LOG})"
                ));
            }
        }
        let mut more = vec![("HGL_HGRAPH_DEPS", deps.as_os_str().to_owned())];
        if local.platform == Platform::Linux {
            more.push(("LD_LIBRARY_PATH", deps.join("lib").into_os_string()));
        }
        // The first SDK is built as every later one: it only reads the dependencies.
        let readable = [release.as_path(), &installer, &date, deps];
        let result = run("step", more, &[stage], &readable, LOG)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_sdk_jobs_clamp_to_known_parallelism() {
        let on = |n| standalone_jobs(Ok(std::num::NonZeroUsize::new(n).unwrap()));
        assert_eq!((on(2), on(16)), (2, 8));
        assert_eq!(standalone_jobs(Err(io::Error::other("unknown"))), 8);
    }

    #[test]
    fn a_failed_fetch_says_how_it_ended_and_what_git_said() {
        let url = "https://reader:hunter2hunter2@forge.example/hgraph.git";
        let why = |run: StepRun, said: &str| {
            fetch_failure("the inputs", url, &run, said).map(|why| {
                let rest = why.strip_prefix("git fetch of the inputs ").unwrap();
                rest.to_owned()
            })
        };
        let exit = |code| StepRun {
            exit: Some(code),
            ..Default::default()
        };
        let error = || Some("no cap".to_owned());
        for (run, how) in [
            (
                StepRun {
                    stopped: true,
                    ..Default::default()
                },
                "was stopped",
            ),
            (
                StepRun {
                    stopped: true,
                    ..exit(143)
                },
                "was stopped (exit 143)",
            ),
            (
                StepRun {
                    limit: Some("time"),
                    ..exit(143)
                },
                "reached its time limit (exit 143)",
            ),
            (
                StepRun {
                    error: error(),
                    ..Default::default()
                },
                "could not start: no cap",
            ),
            (StepRun::default(), "ended without an exit code"),
            (exit(128), "failed with exit 128"),
        ] {
            assert_eq!(why(run, "").as_deref(), Some(how));
        }
        assert_eq!(why(exit(0), "warning: x\n"), None);

        let said = format!(
            "remote: a\nfatal: unable to access '{url}'\nfatal: \
             'https://reader:hunter2hunter2@other.example/'\n\n"
        );
        let told = why(exit(128), &said).unwrap();
        assert!(told.starts_with("failed with exit 128: remote: a; fatal: unable"));
        assert!(!told.contains("hunter2"), "{told}");
        let token = "https://a1b2c3d4e5f6@forge.example/hgraph.git";
        let said = "fatal: could not read from https://a1b2c3d4e5f6@forge.example/";
        let told = fetch_failure("the inputs", token, &exit(128), said).unwrap();
        assert!(!told.contains("a1b2c3"), "{told}");

        // The last lines count, and only so many of them.
        let long = "progress\n".repeat(1000) + "fatal: the reason\n";
        let told = why(exit(1), &long).unwrap();
        assert!(told.ends_with("; fatal: the reason"), "{told}");
        assert!(told.len() < SAID + 50);
        let long = format!("fatal: {} é: the cause", "é".repeat(2000));
        let told = why(exit(1), &long).unwrap();
        assert!(told.ends_with(": the cause"), "{told}");
        assert!(told.starts_with("failed with exit 1: …") && told.len() < SAID + 50);
    }
}
