//! Only the run and report half of the local executor.
use super::{
    ARTIFACT_FILES, ArtifactLimit, Cancel, Executor, HostError, StepRun, StepSpec, Workspace,
    expand_vars, launch::Launcher, wildcard,
};
use crate::build::Platform;
#[cfg(unix)]
use crate::cap::CapSpec;
#[cfg(unix)]
use std::{os::fd::OwnedFd as ArtifactDir, process::Command};
#[cfg(windows)]
mod windows;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
#[cfg(windows)]
use windows::{ArtifactDir, artifact_directory};
mod state;
#[cfg(unix)]
type Identities = Vec<(u64, u64, u32)>;

/// The supervisor owns the work directory above the writable pack. Start
/// there so a confined tester never needs to open its host ancestors.
pub struct Input {
    digest: [u8; 32],
    #[cfg(unix)]
    chain: Identities,
}
#[cfg(unix)]
impl Input {
    fn open(root: &Path, path: &Path) -> std::io::Result<(std::fs::File, Identities)> {
        use rustix::fs::{Mode, OFlags, open, openat};
        use std::os::unix::fs::MetadataExt;
        let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let relative = path
            .strip_prefix(root)
            .map_err(|_| std::io::Error::other("input outside work directory"))?;
        let mut fd = std::fs::File::from(open(root, flags | OFlags::DIRECTORY, Mode::empty())?);
        let m = fd.metadata()?;
        let mut chain = vec![(m.dev(), m.ino(), m.mode())];
        let mut parts = relative.components().peekable();
        while let Some(part) = parts.next() {
            let std::path::Component::Normal(name) = part else {
                return Err(std::io::Error::other("invalid input path"));
            };
            let flags = if parts.peek().is_some() {
                flags | OFlags::DIRECTORY
            } else {
                flags
            };
            fd = openat(&fd, name, flags, Mode::empty())?.into();
            let m = fd.metadata()?;
            chain.push((m.dev(), m.ino(), m.mode()));
        }
        if !fd.metadata()?.is_file() {
            return Err(std::io::Error::other("invalid input"));
        }
        Ok((fd, chain))
    }
    pub fn freeze(root: &Path, path: &Path, digest: [u8; 32]) -> std::io::Result<Self> {
        let (_, chain) = Self::open(root, path)?;
        Ok(Self { digest, chain })
    }
    fn unchanged(&self, root: &Path, path: &Path) -> bool {
        use sha2::{Digest, Sha256};
        let Ok((mut file, chain)) = Self::open(root, path) else {
            return false;
        };
        let mut hash = Sha256::new();
        chain == self.chain
            && std::io::copy(&mut file, &mut hash).is_ok()
            && hash.finalize().as_slice() == self.digest
    }
}

pub struct Local {
    pub launcher: Launcher,
    pub input_root: PathBuf,
    pub inputs: BTreeMap<PathBuf, Input>,
    /// Where the scratch of this run is, if that is outside the tester's root.
    pub place: Option<crate::lane::scratch::Place>,
    pub sdk: BTreeMap<String, String>,
    /// The host's rustup home, which each step may read. Never one that a recipe names.
    pub rustup_home: Option<PathBuf>,
    /// Apple's compiler, which each step of a Mac may read.
    #[cfg(unix)]
    pub apple: std::sync::Arc<super::apple::Host>,
    pub states: state::States,
}

/// What [`packed_command`] accepts. The README lists the same forms.
#[cfg(unix)]
const FORMS: &str = "accepted, joined by `&&`: `cd DIR`, `tar -xf artifacts/PATH`, \
    a program with a slash in its name; the last is a program; paths are relative, no `..`";

/// A part of `run` for a reason, which can go into the message of a failed test: without
/// credentials and absolute paths. Each reader escapes the reason again, so nothing here
/// needs that and the text does not grow. The forms have to fit behind it where it is cut.
///
/// Where an absolute path starts in a script, an option or a URL is not guessed. An argument
/// with a slash has to be a plain relative path, or the part has no excerpt.
#[cfg(unix)]
fn excerpt(args: &[String]) -> Option<String> {
    let name = |c: char| c.is_ascii_alphanumeric() || "._-/".contains(c);
    let relative = |arg: &String| !arg.starts_with(['/', '-']) && arg.chars().all(name);
    if !args.iter().all(|arg| !arg.contains('/') || relative(arg)) {
        return None;
    }
    let plain = |c: char| match c {
        '\'' | '"' => '`',
        '\\' => '?',
        c if c.is_whitespace() => ' ',
        c if !crate::redact::is_plain(c.encode_utf8(&mut [0; 4])) => '?',
        c => c,
    };
    let text = crate::redact::redact(&args.join(" "));
    let text: String = text.chars().map(plain).collect();
    Some(crate::redact::shared(&text, &[], 50))
}

// Run packed entry points with literal arguments. Some packs first unpack a
// declared tar file and change directory before running several suites.
// The driver asks this of each step that is due before the first one starts.
#[cfg(unix)]
pub(crate) fn packed_command(script: &str) -> std::io::Result<Vec<Vec<String>>> {
    let invalid = |why: &str| std::io::Error::other(format!("{why}; {FORMS}"));
    let mut lexer = shlex::Shlex::new(script);
    let words: Vec<String> = lexer.by_ref().collect();
    if lexer.had_error {
        // The words before the open one are whole.
        let part = 1 + words.iter().filter(|word| *word == "&&").count();
        let why = format!("a quote or an escape in part {part} of `run` is not closed");
        return Err(invalid(&why));
    }
    let directory = |s: &str| {
        !s.is_empty()
            // `cd -` and `cd -P` are no names. A path is joined to where the step is.
            && (s.contains('/') || !s.starts_with('-'))
            && Path::new(s).components().all(|c| {
                matches!(
                    c,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            })
    };
    // A program without a slash would be looked up in PATH.
    let relative = |s: &str| s.contains('/') && directory(s);
    let mut commands = Vec::new();
    let mut program = false;
    for (index, args) in words.split(|s| s == "&&").enumerate() {
        program = match args {
            [cd, path] if cd == "cd" && directory(path) => false,
            [tar, flags, path]
                if tar == "tar"
                    && flags == "-xf"
                    && path.starts_with("artifacts/")
                    && relative(path) =>
            {
                false
            }
            [path, ..] if relative(path) => true,
            [] => return Err(invalid(&format!("part {} of `run` is empty", index + 1))),
            _ => {
                let part = match excerpt(args) {
                    Some(text) => format!("`{text}`"),
                    None => format!("part {} of `run`", index + 1),
                };
                return Err(invalid(&format!("{part} is not accepted")));
            }
        };
        commands.push(args.to_vec());
    }
    if !program {
        let last = commands.last().and_then(|args| excerpt(args));
        let last = last.map(|text| format!(" `{text}`")).unwrap_or_default();
        return Err(invalid(&format!("the last part{last} is no program")));
    }
    Ok(commands)
}
/// The directory of an SDK that a step may read whole. One that holds one of
/// `kept`, a run's directory or the tester's root, would show the step what other runs keep
/// there.
#[cfg(unix)]
fn sdk_directory(configured: Option<&String>, kept: &[&Path]) -> std::io::Result<PathBuf> {
    let refused = |why: &str| Err(std::io::Error::other(why));
    let Some(dir) = configured.map(Path::new) else {
        return refused("not configured");
    };
    if !dir.is_absolute() {
        return refused("its path in [tester.sdk] is not absolute");
    }
    // cap takes no link, and a host may configure one.
    let dir = dir.canonicalize()?;
    if kept.iter().any(|kept| kept.starts_with(&dir)) {
        return refused("its path in [tester.sdk] holds the tester's root");
    }
    Ok(dir)
}
#[cfg(unix)]
impl Local {
    fn step_roots(&self, ws: &Workspace, step: &StepSpec) -> std::io::Result<Vec<PathBuf>> {
        let mut roots = vec![PathBuf::from(&ws.src), PathBuf::from(&ws.build)];
        if let Some(dir) = &step.scratch {
            roots.push(dir.into());
            roots.push(super::step_home(dir).into());
        }
        Ok(roots)
    }
    fn run_step_cmd(
        &self,
        ws: &Workspace,
        step: &StepSpec,
        cmd: impl Fn(&mut super::launch::Launch) -> std::io::Result<Command>,
        spec: CapSpec,
        log: &Path,
        cancel: &Cancel,
    ) -> std::io::Result<StepRun> {
        let roots = self.step_roots(ws, step)?;
        let roots: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
        let mut launch = loop {
            match self.launcher.start("step", &roots) {
                Ok(launch) => break launch,
                Err(_) if self.launcher.why() == Some(super::Why::Pending) => {
                    if !self.launcher.none_lost(cancel)? {
                        return Ok(StepRun {
                            stopped: true,
                            ..Default::default()
                        });
                    }
                }
                Err(e) => return Err(e),
            }
        };
        launch.temp = Some(
            tempfile::Builder::new()
                .prefix(".step-runner-")
                .tempdir_in(Path::new(&ws.tmp).canonicalize()?)?,
        );
        launch.registration = step.slice.clone();
        launch.log_budget = step.log_budget;
        launch.packed = true;
        let mut kept = vec![self.input_root.as_path()];
        kept.extend(self.place.as_ref().map(|place| place.root.as_path()));
        for name in &step.sdks {
            let dir = sdk_directory(self.sdk.get(name), &kept)
                .map_err(|e| std::io::Error::other(format!("needs sdk:{name}: {e}")))?;
            launch.readable.push(dir);
        }
        for resource in &step.resources {
            if let Some(dir) = &resource.directory {
                launch.readable.push(dir.path().to_owned());
            }
            let row = &resource.record;
            let name = &row.name;
            let mode = row.mode.as_ref().map_or(String::new(), |m| format!("/{m}"));
            let result = row.reason.as_deref().unwrap_or("taken");
            launch
                .resource_notes
                .push(format!("resource:{name}{mode} {result}"));
        }
        launch.readable.extend(self.rustup_home.clone());
        if step.sockets {
            launch.sockets = step.scratch.as_ref().map(PathBuf::from);
        }
        launch.terminal = step.terminal;
        let cmd = cmd(&mut launch)?;
        Ok(launch.run_piped(&cmd, spec, log, cancel))
    }
}
#[cfg(unix)]
fn artifact_directory(ws: &Workspace, dir: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, open, openat};
    let (root, rel) = [&ws.src, &ws.build, &ws.tmp]
        .into_iter()
        .find_map(|root| dir.strip_prefix(root).ok().map(|rel| (root, rel)))
        .ok_or_else(|| std::io::Error::other("outside workspace"))?;
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut fd = open(root.as_str(), flags, Mode::empty())?;
    for part in rel.components() {
        let std::path::Component::Normal(name) = part else {
            return Err(std::io::Error::other("invalid artifact path"));
        };
        fd = openat(&fd, name, flags, Mode::empty())?;
    }
    Ok(fd)
}

#[cfg(unix)]
pub fn run_capped(cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
    match Launcher::unrecorded().start("step", &[]) {
        Ok(launch) => launch.run_piped(cmd, spec, log, cancel),
        Err(e) => StepRun {
            error: Some(format!("starting the step: {e}")),
            ..StepRun::default()
        },
    }
}

/// Whether `tool` is a program to run: one in a directory of `path`. A packed step
/// unpacks its tests with `tar` at its own place and never looks for it, so for that
/// tool it is `tar` that must be there (hgl-ai#3630).
#[cfg(unix)]
fn has_program(tool: &str, path: &std::ffi::OsStr, tar: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let runs = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    match tool {
        "tar" => runs(tar),
        _ => std::env::split_paths(path).any(|dir| runs(&dir.join(tool))),
    }
}

/// The variables of a step. The step's own, a recipe's among them, win.
#[cfg(unix)]
fn step_env(
    own: &[(String, String)],
    path: Option<String>,
    apple: Option<&super::apple::Tools>,
) -> std::io::Result<BTreeMap<String, String>> {
    let text = |value: std::ffi::OsString| {
        let invalid = |_| std::io::Error::other("the compiler's path is not UTF-8");
        value.into_string().map_err(invalid)
    };
    let mut env = BTreeMap::new();
    let mut path = path.unwrap_or_default();
    if let Some(tools) = apple {
        if !path.is_empty() {
            let joined = tools.path(path.as_ref()).map_err(std::io::Error::other)?;
            path = text(joined)?;
        }
        env.insert("SDKROOT".to_owned(), text(tools.sdk.clone().into())?);
    }
    env.insert("PATH".to_owned(), path);
    env.extend(own.iter().cloned());
    Ok(env)
}

impl Executor for Local {
    fn kind(&self) -> &'static str {
        "local"
    }
    fn platform(&self) -> Platform {
        Platform::current().expect("unsupported platform")
    }
    fn sdk(&self, n: &str) -> Option<String> {
        self.sdk.get(n).cloned()
    }
    fn sdk_names(&self) -> Vec<String> {
        self.sdk.keys().cloned().collect()
    }
    #[cfg(windows)]
    fn has_tool(&self, tool: &str) -> Result<bool, HostError> {
        Ok(windows::has_tool(tool))
    }
    #[cfg(unix)]
    fn has_tool(&self, tool: &str) -> Result<bool, HostError> {
        let mut path = std::env::var_os("PATH").unwrap_or_default();
        match self.apple.tools() {
            Some(Ok(tools)) => path = tools.path(&path).unwrap_or(path),
            // `tool_blocked` looks where the step does, and stops no other step.
            Some(Err(_)) if super::apple::is_compiler(tool) => return Ok(true),
            _ => {}
        }
        Ok(has_program(
            tool,
            &path,
            Path::new(super::launch::packed::TAR),
        ))
    }
    /// `/usr/bin/cc` is there without a compiler, and then only says so.
    #[cfg(unix)]
    fn tool_blocked(
        &self,
        tool: &str,
        env: &[(String, String)],
        _: &Path,
        _: &Cancel,
    ) -> Option<String> {
        let why = self.apple.tools()?.err()?;
        let own = env.iter().rev().find(|(key, _)| key == "PATH");
        let path: std::ffi::OsString = match own {
            Some((_, path)) => path.into(),
            None => std::env::var_os("PATH").unwrap_or_default(),
        };
        super::apple::lacks(tool, &path, None)
            .then(|| format!("{why}. Repair: {}", super::apple::REPAIR))
    }
    fn no_room(&self, log: &[u8]) -> Option<String> {
        self.place.as_ref()?.spoiled(log)
    }
    fn verify_retry(&self) -> bool {
        self.inputs
            .iter()
            .all(|(path, input)| input.unchanged(&self.input_root, path))
    }
    fn prepare_step_dirs(&self, ws: &Workspace, indices: &[usize]) -> Result<String, HostError> {
        let create = || -> std::io::Result<String> {
            #[cfg(unix)]
            let root = Path::new(&ws.tmp).canonicalize()?;
            #[cfg(windows)]
            let pin = ArtifactDir::open(Path::new(&ws.tmp), false)?;
            #[cfg(windows)]
            let root = pin.path();
            for index in indices {
                let dir = root.join(format!("s{index}"));
                match std::fs::create_dir(&dir) {
                    Ok(()) => {}
                    Err(e)
                        if e.kind() == std::io::ErrorKind::AlreadyExists
                            && dir.symlink_metadata()?.is_dir() => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(root.display().to_string())
        };
        create().map_err(|e| HostError::Failed(e.to_string()))
    }

    fn attempt(
        &self,
        ws: &Workspace,
        step: &StepSpec,
        cancel: &Cancel,
    ) -> Result<Workspace, HostError> {
        self.states
            .attempt(ws, step, cancel)
            .map_err(|e| HostError::Failed(e.to_string()))
    }
    fn settle(&self, step: &StepSpec, keep: bool) -> bool {
        self.states.settle(&step.name, keep);
        keep && self.states.unchanged(&step.name)
    }

    #[cfg(unix)]
    fn check_command(&self, script: &str) -> Result<(), String> {
        packed_command(script).map(drop).map_err(|e| e.to_string())
    }

    #[cfg(windows)]
    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        super::until_let(cancel, || self.launcher.run(ws, step, log, cancel))
    }
    #[cfg(unix)]
    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        let spec = CapSpec::new(step.mem_bytes)
            .with_time(step.time)
            .with_address_limit(step.address_limit)
            .with_pooled(step.pooled);
        // Without a compiler a step that needs none still runs. The launcher looks for one
        // of the step's own once the pack is there.
        let (apple, none) = match self.apple.tools() {
            Some(Ok(tools)) => (Some(tools), None),
            Some(Err(why)) => (None, Some(why)),
            None => (None, None),
        };
        let mut needs = step.tools.clone();
        needs.retain(|(_, tool)| none.is_some() && super::apple::is_compiler(tool));
        let cmd = |launch: &mut super::launch::Launch| {
            let root = Path::new(&ws.src).canonicalize()?;
            let cwd = root.join(&step.cwd).canonicalize()?;
            if !cwd.starts_with(&root) {
                return Err(std::io::Error::other("invalid working directory"));
            }
            let env = step_env(&step.env, std::env::var("PATH").ok(), apple.as_ref())?;
            let program = self.launcher.program()?;
            let apple = apple.as_ref().map(|tools| tools.root.clone());
            launch.readable.extend(apple);
            super::launch::packed::command_in(
                &program,
                &root,
                &cwd,
                &step.script,
                &env,
                &needs,
                step.final_output_only,
            )
        };
        let mut run = super::until_let(cancel, || {
            let run = self.run_step_cmd(ws, step, cmd, spec, log, cancel);
            run.unwrap_or_else(|e| StepRun {
                error: Some(e.to_string()),
                ..Default::default()
            })
        });
        if run.blocked
            && let Some(why) = none
            && let Some(need) = run.error.take()
        {
            let repair = super::apple::REPAIR;
            run.error = Some(format!("needs {need}: {why}. Repair: {repair}"));
        }
        // The path comes last: a long one is cut.
        if let Some((path, cause)) = &run.unfit
            && let Some(by) = self.states.left_by(ws, path)
        {
            let why = format!("{cause}, left by the step {by}: {}", path.display());
            let why = crate::redact::single_line(&why, 240);
            run.error = Some(format!("test command could not start: {why}"));
        }
        run
    }
    fn collect(
        &self,
        ws: &Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        mut target: super::ArtifactTarget<'_>,
        cancel: &Cancel,
    ) -> super::Collected {
        let base = Path::new(&ws.src).join(cwd);
        let mut out = super::Collected::default();
        let mut total = 0u64;
        let limit = target.limit;
        // Something that matches could not be read. Whatever its name is now, the
        // attempt can make a report of it.
        let mut unread = false;
        // A glob matches files in a single directory. Use its ordinal
        // instead of copying absolute or child-controlled parent paths.
        for (index, p) in patterns.iter().enumerate() {
            let dest = target.dir.join(index.to_string());
            let p = expand_vars(p, env);
            let full = if Path::new(&p).is_absolute() {
                PathBuf::from(&p)
            } else {
                base.join(&p)
            };
            let (Some(dir), Some(pat)) = (full.parent(), full.file_name()) else {
                continue;
            };
            let pat = pat.to_string_lossy();
            let selects_xml = can_match_xml(&pat);
            let directory = match artifact_directory(ws, dir) {
                Ok(fd) => fd,
                // A glob in a directory that was never produced has no matches.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    unread = true;
                    out.reports_incomplete |= selects_xml;
                    continue;
                }
            };
            #[cfg(unix)]
            let entries = rustix::fs::Dir::read_from(&directory);
            #[cfg(windows)]
            let entries = std::fs::read_dir(directory.path());
            let Ok(entries) = entries else {
                unread = true;
                out.reports_incomplete |= selects_xml;
                continue;
            };
            let mut names = Vec::new();
            for entry in entries {
                let Ok(entry) = entry else {
                    unread = true;
                    out.reports_incomplete |= selects_xml;
                    continue;
                };
                let name = entry.file_name();
                #[cfg(windows)]
                match name.to_str() {
                    Some(n) if wildcard(&pat, n) => names.push(n.to_owned()),
                    Some(_) => (),
                    None => {
                        unread = true;
                        out.reports_incomplete |= selects_xml;
                    }
                }
                #[cfg(unix)]
                if let Ok(n) = name.to_str() {
                    if n != "." && n != ".." && wildcard(&pat, n) {
                        names.push(n.to_owned());
                    }
                } else if wildcard(&pat, name.to_bytes()) {
                    unread = true;
                    out.reports_incomplete |= name.to_bytes().ends_with(b".xml");
                }
            }
            names.sort();
            for name in names {
                if cancel.is_cancelled() {
                    out.reports_incomplete = true;
                    return out;
                }
                let copy = copy_artifact(
                    &directory,
                    dir,
                    &name,
                    &dest,
                    &mut target,
                    out.files.len(),
                    (limit, total),
                );
                match copy {
                    Ok(Some((path, len))) => {
                        total += len;
                        out.files.push((path, len));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        unread = true;
                        out.reports_incomplete |= name.ends_with(".xml");
                        let name = crate::redact::single_line(&name, 200);
                        out.left_out.push(format!("{name} {e}"));
                    }
                }
            }
        }
        // The attempt can open what is closed here, and move or rename it. The
        // workspace was listed when it was made, so its files are known all the same.
        if target.before && unread {
            for (path, version) in self.states.files(ws) {
                let seen = target.seen.files.entry(version);
                let seen = seen.or_insert_with(|| super::Seen::of(None));
                seen.paths.insert(path);
            }
        }
        out
    }
}

/// Match the required suffix backwards. A star can absorb any remaining
/// suffix bytes, and the rest of the glob can match an arbitrary prefix.
fn can_match_xml(pattern: &str) -> bool {
    let mut pattern = pattern.bytes().rev();
    for byte in b".xml".iter().rev() {
        match pattern.next() {
            Some(b'*') => return true,
            Some(b'?') => {}
            Some(c) if c == *byte => {}
            _ => return false,
        }
    }
    true
}

#[test]
fn xml_globs_allow_wildcards_in_the_suffix() {
    for glob in ["*.xml", "*", "report.???", "a*x?l", "????", ".xml"] {
        assert!(can_match_xml(glob), "{glob}");
    }
    for glob in ["*.txt", "report.xml.bak", "*.x?z", "xml", "???"] {
        assert!(!can_match_xml(glob), "{glob}");
    }
}

/// Hashes the bytes that its destination took.
struct Hashed<W> {
    to: W,
    hash: sha2::Sha256,
}
impl<W: std::io::Write> std::io::Write for Hashed<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.to.write(bytes)?;
        sha2::Digest::update(&mut self.hash, &bytes[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.to.flush()
    }
}

fn copy_hashed(
    from: &mut impl std::io::Read,
    to: impl std::io::Write,
) -> std::io::Result<(u64, [u8; 32])> {
    use sha2::Digest;
    let hash = sha2::Sha256::new();
    let mut to = Hashed { to, hash };
    let size = std::io::copy(from, &mut to)?;
    Ok((size, to.hash.finalize().into()))
}

#[test]
fn a_copy_is_hashed_as_its_destination_took_it() {
    use sha2::Digest;
    struct Short(Vec<u8>);
    impl std::io::Write for Short {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let n = bytes.len().min(7);
            self.0.extend_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let from: Vec<u8> = (0..100_000u32).map(|n| n as u8).collect();
    let mut to = Short(Vec::new());
    let (size, hash) = copy_hashed(&mut &from[..], &mut to).unwrap();
    assert_eq!((size, &to.0), (from.len() as u64, &from));
    assert_eq!(hash, <[u8; 32]>::from(sha2::Sha256::digest(&from)));
}

/// Why a file is not kept, with its size and the limit.
fn refusal(
    meta: &std::fs::Metadata,
    count: usize,
    ArtifactLimit(limit): ArtifactLimit,
    used: u64,
) -> Option<String> {
    let show = crate::cap::format_size;
    let size = show(meta.len());
    if !meta.is_file() {
        Some("is not a regular file".into())
    } else if count >= ARTIFACT_FILES {
        Some(format!(
            "({size}): a step keeps at most {ARTIFACT_FILES} files"
        ))
    } else if meta.len() > limit.saturating_sub(used) {
        let used = match used {
            0 => String::new(),
            used => format!(", {} used", show(used)),
        };
        let limit = show(limit);
        Some(format!(
            "({size}): a step keeps {limit} of artifacts (tester.step_artifacts_mib){used}"
        ))
    } else {
        None
    }
}

impl super::Seen {
    fn of(path: Option<PathBuf>) -> Self {
        Self {
            paths: path.into_iter().collect(),
            others: super::Others::Seen,
            digest: None,
            unchanged: false,
        }
    }
}

#[cfg(unix)]
fn file_version(meta: &std::fs::Metadata) -> super::FileVersion {
    use std::os::unix::fs::MetadataExt;
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
    )
}

/// Ok(None) is a previously seen version, not a missing report.
fn copy_artifact(
    directory: &ArtifactDir,
    dir: &Path,
    name: &str,
    dest: &Path,
    target: &mut super::ArtifactTarget<'_>,
    count: usize,
    (limit, used): (ArtifactLimit, u64),
) -> std::io::Result<Option<(PathBuf, u64)>> {
    use super::Others;
    #[cfg(unix)]
    use rustix::fs::{Mode, OFlags, openat};
    use std::collections::btree_map::Entry;
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let report = name.ends_with(".xml");
    #[cfg(windows)]
    let mut file = directory.read(name)?;
    #[cfg(unix)]
    let mut file = std::fs::File::from(openat(
        directory,
        name,
        OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    let refused = refusal(&meta, count, limit, used).map(std::io::Error::other);
    #[cfg(windows)]
    let version = windows::version(&file)?;
    #[cfg(unix)]
    let version = file_version(&meta);
    // Inventory every version even at the limit, so retries
    // continue to exclude unchanged first-attempt reports.
    let path = dir.join(name);
    let aliased = || std::io::Error::other("moved, or has two names");
    // The bytes of a file that is only handed on say nothing about its other names.
    let mut handed_on = false;
    match target.seen.files.entry(version) {
        Entry::Vacant(entry) => {
            entry.insert(super::Seen::of(Some(path)));
        }
        Entry::Occupied(mut entry) if target.before => {
            entry.get_mut().paths.insert(path);
            return Ok(None);
        }
        Entry::Occupied(mut entry) if !report && !matches!(entry.get().others, Others::Seen) => {
            match &entry.get().others {
                Others::Kept(kept) if *kept == path => return Ok(None),
                Others::Kept(_) => return Err(aliased()),
                _ => entry.get_mut().others = Others::Kept(path),
            }
            handed_on = true;
        }
        Entry::Occupied(mut entry) if entry.get().paths.contains(&path) => {
            // One comparison is enough for all the names of a file.
            if !meta.is_file() || entry.get().unchanged {
                return Ok(None);
            }
            let Some(before) = entry.get().digest else {
                let unread = || std::io::Error::other("was not read before the test");
                return Err(refused.unwrap_or_else(unread));
            };
            let limit = meta.len() + 1;
            if copy_hashed(&mut file.by_ref().take(limit), std::io::sink())?.1 == before {
                entry.get_mut().unchanged = true;
                return Ok(None);
            }
            // Not read again until the copy below is whole. Its other names are now
            // names of this report.
            entry.get_mut().digest = None;
            entry.get_mut().paths = [path].into();
            std::io::Seek::rewind(&mut file)?;
        }
        Entry::Occupied(_) => return Err(aliased()),
    }
    if let Some(e) = refused {
        return Err(e);
    }
    std::fs::create_dir_all(dest)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dest)?;
    let (bytes, digest) = copy_hashed(&mut file.take(meta.len() + 1), &mut tmp)?;
    if bytes != meta.len() {
        return Err(std::io::Error::other("changed while it was copied"));
    }
    if !handed_on && let Some(seen) = target.seen.files.get_mut(&version) {
        seen.digest = Some(digest);
    }
    let to = dest.join(name);
    #[cfg(unix)]
    tmp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(
            meta.permissions().mode() & 0o777,
        ))?;
    tmp.persist_noclobber(&to)?;
    Ok(Some((to, bytes)))
}

/// The tester's own directories are canonical, which on Windows is the `\\?\` form.
#[cfg(windows)]
#[test]
fn a_report_below_the_output_directory_is_found_from_canonical_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    assert!(root.to_str().unwrap().starts_with(r"\\?\"));
    let [pack, out, tmp, kept] = ["pack", "output", "scratch", "kept"].map(|name| {
        let path = root.join(name);
        std::fs::create_dir(&path).unwrap();
        path
    });
    std::fs::create_dir(out.join("sub")).unwrap();
    std::fs::write(out.join("sub").join("x.xml"), "<testsuite/>").unwrap();
    let ws = Workspace::of(&pack, &out, &tmp);
    let local = Local {
        launcher: Launcher::default(),
        input_root: root.clone(),
        inputs: Default::default(),
        place: None,
        sdk: Default::default(),
        rustup_home: None,
        states: Default::default(),
    };
    let env = [("HGL_AI_BUILD_DIR".to_owned(), ws.build.clone())];
    let target = super::ArtifactTarget {
        before: false,
        dir: &kept,
        seen: &mut Default::default(),
        limit: Default::default(),
    };
    let patterns = ["$HGL_AI_BUILD_DIR/sub/*.xml".to_owned()];
    let found = local.collect(&ws, "", &patterns, &env, target, &Cancel::default());
    let files: Vec<_> = found.files.into_iter().map(|(path, _)| path).collect();
    assert_eq!(files, [kept.join("0").join("x.xml")]);
}

#[cfg(unix)]
#[test]
fn the_names_of_an_unchanged_file_are_compared_once() {
    let dir = tempfile::tempdir().unwrap();
    let reports = dir.path().join("reports");
    std::fs::create_dir(&reports).unwrap();
    std::fs::write(reports.join("a.xml"), "old").unwrap();
    std::fs::hard_link(reports.join("a.xml"), reports.join("b.xml")).unwrap();
    let directory: std::os::fd::OwnedFd = std::fs::File::open(&reports).unwrap().into();
    let mut seen = super::ArtifactVersions::default();
    let mut collect = |name: &str, before: bool| {
        let limit = ArtifactLimit::default();
        let dest = dir.path().join(if before { "before" } else { "after" });
        let mut target = super::ArtifactTarget {
            before,
            dir: &dest,
            seen: &mut seen,
            limit,
        };
        let copy = copy_artifact(
            &directory,
            &reports,
            name,
            &dest,
            &mut target,
            0,
            (limit, 0),
        );
        copy.unwrap().is_some()
    };
    assert!(collect("a.xml", true) && !collect("b.xml", true));
    assert!(!collect("a.xml", false));
    // Other bytes of the same version: only one more comparison could tell.
    let time = reports
        .join("a.xml")
        .metadata()
        .unwrap()
        .modified()
        .unwrap();
    std::fs::write(reports.join("a.xml"), "new").unwrap();
    let file = std::fs::File::options()
        .write(true)
        .open(reports.join("a.xml"));
    file.unwrap().set_modified(time).unwrap();
    assert!(!collect("b.xml", false));
}

#[cfg(unix)]
#[test]
fn only_packed_programs_are_test_commands() {
    assert!(packed_command("cargo test").is_err());
    assert!(packed_command("tests/check && cargo build").is_err());
    assert!(packed_command("../other/test").is_err());
    assert!(packed_command("tests/check 'one two' --format=json").is_ok());
    assert!(
        packed_command("tar -xf artifacts/build/test.tar && cd units/demo && tests/check").is_ok()
    );
}

/// hgl-ai#7140: the author of a step could not see which part was wrong, nor what is right.
#[cfg(unix)]
#[test]
fn a_refused_command_names_its_part_and_the_accepted_forms() {
    let long = format!("cargo {}", "x".repeat(400));
    let controls = format!("cargo '{}'", "\u{1b}".repeat(50));
    let quotes = format!("cargo '{}'", "\"".repeat(50));
    let long_cd = format!("cd {}", "x".repeat(400));
    let members = "`tar -xf artifacts/x/x.tar.gz one two` is not accepted; ";
    for (script, part) in [
        (
            "tar -xf artifacts/x/x.tar.gz one two && tests/check",
            members,
        ),
        ("tar -xf artifacts/x/x.tar.gz one two", members),
        (
            "tar -xf build/x.tar && tests/check",
            "`tar -xf build/x.tar` is not accepted; ",
        ),
        (
            "tests/check && cd .. && tests/more",
            "`cd ..` is not accepted; ",
        ),
        (
            "tests/check && cd units",
            "the last part `cd units` is no program; ",
        ),
        ("tests/check &&", "part 2 of `run` is empty; "),
        ("", "part 1 of `run` is empty; "),
        (
            "tests/first && tests/second 'arg && more",
            "a quote or an escape in part 2 of `run` is not closed; ",
        ),
        (
            "tests/check one\\",
            "a quote or an escape in part 1 of `run` is not closed; ",
        ),
        // Quotes do not keep `&&` in an argument.
        ("tests/check '&&'", "part 2 of `run` is empty; "),
        (long.as_str(), "`cargo xxx"),
        (controls.as_str(), "`cargo ????"),
        (quotes.as_str(), "`cargo ````"),
        (long_cd.as_str(), "the last part `cd xxx"),
        ("cd 'an example/x'", "the last part is no program; "),
        (
            "cargo test units/a ../b",
            "`cargo test units/a ../b` is not accepted; ",
        ),
        // The message of a failed test keeps other paths, so a part that can have an absolute
        // one is told by its number.
        (
            "/srv/example/../check --all",
            "part 1 of `run` is not accepted; ",
        ),
        (
            "tests/a && //srv/example/check",
            "part 2 of `run` is not accepted; ",
        ),
        (
            "'///srv/an example/check' --all",
            "part 1 of `run` is not accepted; ",
        ),
        (
            "cargo --root=//srv/example",
            "part 1 of `run` is not accepted; ",
        ),
        ("cargo -I/srv/example", "part 1 of `run` is not accepted; "),
        (
            "cargo '\"/srv/example\"'",
            "part 1 of `run` is not accepted; ",
        ),
        (
            "tests/a && sh -c 'case x in x)//srv/example;; esac'",
            "part 2 of `run` is not accepted; ",
        ),
    ] {
        let why = packed_command(script).unwrap_err().to_string();
        assert!(why.starts_with(part), "{script}: {why}");
        assert!(why.ends_with(FORMS), "{script}: {why}");
        assert!(!why.contains("srv"), "{script}: {why}");
        // The launcher cuts it twice, and the hub's copy again behind the longer of the two
        // starts. Nothing is lost or escaped on the way.
        let launcher = crate::redact::single_line(&why, 240);
        assert_eq!(crate::redact::single_line(&launcher, 240), why);
        let reason = format!("test command could not start: {why}");
        assert_eq!(crate::redact::shared(&reason, &[], 300), reason);
        assert_eq!(crate::redact::shared_lines(&reason, &[]), reason);
    }
}

#[cfg(unix)]
#[test]
fn a_packed_suite_directory_can_be_one_name_but_its_program_cannot() {
    for dir in ["units", "./units", "units/demo", ".", "-suite/demo", "./-P"] {
        let script = format!("cd {dir} && tests/check");
        assert!(packed_command(&script).is_ok(), "{script}");
    }
    for dir in ["''", "-", "-P", "..", "units/..", "/units"] {
        let script = format!("cd {dir} && tests/check");
        assert!(packed_command(&script).is_err(), "{script}");
    }
    assert!(packed_command("-suite/tests/check --all").is_ok());
    assert!(packed_command("cd units && check").is_err());
    assert!(packed_command("cd units && -check").is_err());
    assert!(packed_command("cd units").is_err());
}

#[cfg(unix)]
#[test]
fn an_sdk_is_an_absolute_directory_that_does_not_hold_the_testers_root() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().canonicalize().unwrap();
    let work = at.join("root/logs/run/work");
    let sdk = at.join("sdk");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir(&sdk).unwrap();
    let link = |name: &str, to: &Path| {
        let link = at.join(name);
        std::os::unix::fs::symlink(to, &link).unwrap();
        link
    };
    let of = |path: &Path| sdk_directory(Some(&path.display().to_string()), &[&work]);
    assert_eq!(of(&sdk).unwrap(), sdk);
    assert_eq!(of(&link("to-sdk", &sdk)).unwrap(), sdk);
    // This one exists, wherever the test runs.
    let e = of(Path::new(".")).unwrap_err().to_string();
    assert!(e.contains("not absolute"), "{e}");
    for above in [
        PathBuf::from("/"),
        at.clone(),
        at.join("root"),
        link("to-root", &at),
    ] {
        let e = of(&above).unwrap_err().to_string();
        assert!(e.contains("holds the tester's root"), "{e}");
    }
    assert!(of(&at.join("absent")).is_err());
    assert!(sdk_directory(None, &[&work]).is_err());
}

#[cfg(unix)]
#[test]
fn retry_refuses_a_replaced_parent_even_with_identical_file_bytes() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let tests = root.join("tests");
    let path = tests.join("check");
    std::fs::create_dir(&tests).unwrap();
    std::fs::write(&path, b"test").unwrap();
    let input = Input::freeze(&root, &path, Sha256::digest(b"test").into()).unwrap();
    assert!(input.unchanged(&root, &path));
    assert!(Input::open(&tests, &tests.join("../tests/check")).is_err());
    let saved = root.join("saved");
    std::fs::rename(&tests, &saved).unwrap();
    std::os::unix::fs::symlink(&saved, &tests).unwrap();
    assert!(!input.unchanged(&root, &path));
    std::fs::remove_file(&tests).unwrap();
    std::fs::create_dir(&tests).unwrap();
    std::fs::hard_link(saved.join("check"), &path).unwrap();
    assert!(Input::open(&tests, &saved.join("check")).is_err());
    assert!(!input.unchanged(&root, &path));
}

#[cfg(unix)]
#[test]
fn verification_needs_only_search_access_above_the_work_directory() {
    use sha2::{Digest, Sha256};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("restricted");
    let root = parent.join("work");
    let path = root.join("program");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(&path, b"test").unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o100)).unwrap();
    let verified = Input::freeze(&root, &path, Sha256::digest(b"test").into())
        .map(|input| input.unchanged(&root, &path));
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(verified.unwrap());
}

/// hgl-ai#3630: `tool:tar` is about the `tar` that unpacks a packed step.
#[cfg(unix)]
#[test]
fn the_tar_tool_is_the_one_that_a_packed_step_unpacks_with() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let program = |path: &Path, mode: u32| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let bin = dir.path().join("bin");
    program(&bin.join("tar"), 0o755);
    program(&bin.join("other"), 0o755);
    let path = std::env::join_paths([&bin]).unwrap();
    let packed = dir.path().join("usr/bin/tar");
    // A `tar` that a search of the path finds is not the one that unpacks.
    assert!(!has_program("tar", &path, &packed));
    assert!(has_program("other", &path, &packed));
    assert!(!has_program("missing", &path, &packed));
    program(&packed, 0o644);
    assert!(!has_program("tar", &path, &packed));
    program(&packed, 0o755);
    assert!(has_program("tar", std::ffi::OsStr::new(""), &packed));
}

/// hgl-ai#6124: a step finds Apple's real compiler before `/usr/bin/cc`, and a recipe can
/// still name another SDK.
#[cfg(unix)]
#[test]
fn a_step_has_the_real_compiler_and_its_sdk() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let bin = root.join("usr/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(root.join("SDKs/MacOSX.sdk")).unwrap();
    for name in ["cc", "clang"] {
        std::fs::write(bin.join(name), "").unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(bin.join(name), mode).unwrap();
    }
    let tools = super::apple::at(&root).unwrap();
    let host = || Some("/opt/bin:/usr/bin:/bin".to_owned());
    let own = |name: &str| vec![(name.to_owned(), "recipe".to_owned())];

    let env = step_env(&own("OTHER"), host(), Some(&tools)).unwrap();
    let path = format!("/opt/bin:{}:/usr/bin:/bin", bin.display());
    assert_eq!(env["PATH"], path);
    assert_eq!(env["SDKROOT"], tools.sdk.display().to_string());
    assert_eq!(env["OTHER"], "recipe");
    for name in ["PATH", "SDKROOT"] {
        let env = step_env(&own(name), host(), Some(&tools)).unwrap();
        assert_eq!(env[name], "recipe");
    }
    // As on Linux, and on a Mac without a compiler.
    let env = step_env(&[], host(), None).unwrap();
    assert_eq!(env, BTreeMap::from([("PATH".to_owned(), host().unwrap())]));
}

/// hgl-ai#6124: the compiler is looked for where the step looks, and one that is missing
/// stops only its own step.
#[cfg(unix)]
#[test]
fn a_step_without_a_compiler_is_blocked_unless_its_own_path_has_one() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let found = Err("no C compiler".to_owned());
    let local = Local {
        launcher: Launcher::unrecorded(),
        input_root: dir.path().into(),
        inputs: Default::default(),
        place: None,
        sdk: Default::default(),
        rustup_home: None,
        apple: std::sync::Arc::new(super::apple::Host::with(found)),
        states: Default::default(),
    };
    let blocked = |tool: &str| {
        let env = [("PATH".to_owned(), dir.path().display().to_string())];
        local.tool_blocked(tool, &env, dir.path(), &Cancel::default())
    };
    let cc = dir.path().join("cc");
    std::fs::write(&cc, "").unwrap();
    let mode = |mode| std::fs::set_permissions(&cc, std::fs::Permissions::from_mode(mode));
    mode(0o644).unwrap();
    let why = blocked("cc").unwrap();
    assert!(why.starts_with("no C compiler. Repair: "), "{why}");
    assert!(!why.contains('\n'), "{why}");
    assert!(blocked("git").is_none());
    // One that others can run, and this account only if it is root.
    mode(0o655).unwrap();
    let root = cc.metadata().unwrap().uid() == 0;
    assert_eq!(blocked("cc").is_none(), root);
    mode(0o755).unwrap();
    assert!(blocked("cc").is_none());
    // Never the missing need that stops the other steps.
    assert!(matches!(local.has_tool("cc"), Ok(true)));
}
