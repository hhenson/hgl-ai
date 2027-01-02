//! Private names for a Linux job, installed before cap applies Landlock.
//! Grants, cleanup records and artifact walks keep their host paths.
use super::{Executor, Workspace};
use std::cmp::Reverse;
use std::ffi::{CStr, CString};
use std::io::{self, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::ptr;
use std::sync::Mutex;

#[derive(Clone)]
struct Bind {
    host: CString,
    source: CString,
    guest: CString,
}

#[derive(Clone, Default)]
pub(crate) struct Mounts {
    binds: Vec<Bind>,
    sdk_key: Option<String>,
}

enum SetupError {
    Unshare(io::Error),
    Mount(io::Error),
}

impl From<io::Error> for SetupError {
    fn from(error: io::Error) -> Self {
        Self::Mount(error)
    }
}

impl Mounts {
    pub fn for_job(ws: &Workspace, exec: &dyn Executor) -> io::Result<Self> {
        let sdks = exec
            .sdk_names()
            .into_iter()
            .filter_map(|name| exec.sdk(&name).map(|path| (name, path)));
        // The names must be distinct without mounts too.
        let mut mounts = Self::new(ws, sdks)?;
        if !permitted()? {
            mounts.binds.clear();
        }
        Ok(mounts)
    }

    pub fn new(ws: &Workspace, sdks: impl Iterator<Item = (String, String)>) -> io::Result<Self> {
        let mut mounts = Self::default();
        mounts.add(&ws.src, "src")?;
        mounts.add(&ws.build, "build")?;
        let first_sdk = mounts.binds.len();
        for (name, path) in sdks {
            if Path::new(&path).is_dir() {
                let key = crate::recipe::sdk_var(&name);
                if !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                    return Err(io::Error::other("invalid SDK mount name"));
                }
                mounts.add(&path, &key)?;
            }
        }
        // Job roots change on every build. Hash only SDK binds, framing
        // each name and resolved path with its terminating NUL.
        let mut roots: Vec<_> = mounts.binds[first_sdk..].iter().collect();
        if !roots.is_empty() {
            use sha2::{Digest, Sha256};

            roots.sort_unstable_by(|a, b| a.guest.cmp(&b.guest));
            let mut hash = Sha256::new();
            for root in roots {
                hash.update(root.guest.as_bytes_with_nul());
                hash.update(root.source.as_bytes_with_nul());
            }
            mounts.sdk_key = Some(format!(":sdks:{:x}", hash.finalize()));
        }
        // SDK prefixes may nest. Match the longest first.
        mounts.longest_first();
        Ok(mounts)
    }

    pub fn map_environment(&self, env: &mut [(String, String)]) {
        for (key, value) in env {
            *value = self.translate(value);
            if key == "CCACHE_NAMESPACE"
                && let Some(suffix) = &self.sdk_key
            {
                value.push_str(suffix);
            }
        }
    }

    /// Whether the steps see the same names in each job.
    pub fn private(&self) -> bool {
        !self.binds.is_empty()
    }

    fn longest_first(&mut self) {
        self.binds.sort_by_key(|b| Reverse(b.host.as_bytes().len()));
    }

    // Keep offsets into the original XML intact. Only the parsed diagnostic
    // fields and the supervisor's error message are intended for display.
    pub fn restore(&self, value: &mut String) {
        if value.contains("/mnt/hgl/") {
            let mut log = Log::new(Vec::new(), self.clone());
            log.write_all(value.as_bytes()).unwrap();
            log.flush().unwrap();
            *value = String::from_utf8(log.file).unwrap();
        }
    }

    fn add(&mut self, host: &str, name: &str) -> io::Result<()> {
        let path = Path::new(host);
        if !path.is_absolute() || path.parent().is_none() || path.starts_with("/mnt") {
            return Err(io::Error::other("invalid job mount source"));
        }
        let source = path.canonicalize()?;
        self.add_resolved(host, name, &source)
    }

    fn add_resolved(&mut self, host: &str, name: &str, source: &Path) -> io::Result<()> {
        if source.parent().is_none() || source.starts_with("/mnt") {
            return Err(io::Error::other(format!(
                "invalid job mount source {host} resolves to {}",
                source.display()
            )));
        }
        let guest = CString::new(format!("/mnt/hgl/{name}"))?;
        if self.binds.iter().any(|bind| bind.guest == guest) {
            return Err(io::Error::other(format!(
                "duplicate job mount /mnt/hgl/{name}"
            )));
        }
        self.binds.push(Bind {
            // Translate and restore the configured spelling even for aliases.
            source: CString::new(source.as_os_str().as_encoded_bytes())?,
            host: CString::new(host.trim_end_matches('/'))?,
            guest,
        });
        Ok(())
    }

    pub fn translate(&self, value: &str) -> String {
        let mut out = value.to_owned();
        for bind in &self.binds {
            let host = bind.host.to_str().unwrap();
            let guest = bind.guest.to_str().unwrap();
            let matches = out
                .match_indices(host)
                .map(|(start, _)| start..start + host.len());
            if let Some(mapped) = crate::redact::replace_path_matches(&out, matches, |span| {
                let tail = &out[span.end..];
                (tail.is_empty()
                    || tail.starts_with(char::is_whitespace)
                    || tail.starts_with(['/', ':', ';', ',', '"', '\'']))
                .then_some((span.end, guest))
            }) {
                out = mapped;
            }
        }
        out
    }

    /// Without mounts the command keeps the host's paths and starts as it is.
    pub fn install(&self, command: &mut Command) -> io::Result<()> {
        if self.binds.is_empty() {
            return Ok(());
        }
        let cwd = command.get_current_dir().unwrap_or(Path::new("/"));
        let mut setup = self.setup(&cwd.to_string_lossy())?;
        // SAFETY: `setup` keeps to what a child may do before exec.
        unsafe {
            command.pre_exec(move || {
                setup().map_err(|error| match error {
                    SetupError::Unshare(e) | SetupError::Mount(e) => e,
                })
            });
        }
        Ok(())
    }

    /// Makes the mounts in a forked child.
    fn setup(
        &self,
        cwd: &str,
    ) -> io::Result<impl FnMut() -> Result<(), SetupError> + Send + Sync + use<>> {
        let cwd = CString::new(self.translate(cwd))?;
        let mounts = self.clone();
        // SAFETY: no preconditions. Preserve numeric IDs. A non-root exec
        // loses the capabilities used to set up the namespace.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        if uid == 0 {
            return Err(io::Error::other("job mounts require a non-root builder"));
        }
        let users = format!("{uid} {uid} 1\n");
        let groups = format!("{gid} {gid} 1\n");
        // SAFETY: prepare all storage before fork. Only raw syscalls and
        // errno handling in the child, no allocation, locks or shell.
        Ok(move || unsafe {
            check(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS))
                .map_err(SetupError::Unshare)?;
            mapping(c"/proc/self/uid_map", users.as_bytes())?;
            mapping(c"/proc/self/setgroups", b"deny")?;
            mapping(c"/proc/self/gid_map", groups.as_bytes())?;
            check(libc::mount(
                ptr::null(),
                c"/".as_ptr(),
                ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                ptr::null(),
            ))?;
            check(libc::mount(
                c"tmpfs".as_ptr(),
                c"/mnt".as_ptr(),
                c"tmpfs".as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV,
                c"mode=755,size=1m".as_ptr().cast(),
            ))?;
            check(libc::mkdir(c"/mnt/hgl".as_ptr(), 0o755))?;
            for bind in &mounts.binds {
                check(libc::mkdir(bind.guest.as_ptr(), 0o755))?;
                check(libc::mount(
                    bind.source.as_ptr(),
                    bind.guest.as_ptr(),
                    ptr::null(),
                    libc::MS_BIND | libc::MS_REC,
                    ptr::null(),
                ))?;
            }
            check(libc::chdir(cwd.as_ptr()))?;
            check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
            Ok(())
        })
    }
}

/// Whether this host lets the builder make a job's private mounts. AppArmor can refuse
/// them to a program without a profile, as Ubuntu does. One trial for the process: another
/// error than a refusal decides nothing, and the next job tries again.
fn permitted() -> io::Result<bool> {
    static PERMITTED: Mutex<Option<bool>> = Mutex::new(None);
    decide(&PERMITTED, trial)
}

#[cfg(all(test, feature = "integration"))]
pub(super) fn require_private_mounts(test: &str) -> bool {
    let reason = if unsafe { libc::geteuid() } == 0 {
        "private job mounts require a non-root builder"
    } else {
        match permitted() {
            Ok(true) => return true,
            Ok(false) => "the host refuses private job mounts",
            Err(error) if error.raw_os_error() == Some(libc::EROFS) => {
                "the host's read-only filesystem prevents private job mounts"
            }
            Err(error) => panic!("cannot probe private job mounts: {error}"),
        }
    };
    writeln!(io::stderr().lock(), "not run: {test}: {reason}").unwrap();
    false
}

fn decide(
    cache: &Mutex<Option<bool>>,
    trial: impl FnOnce() -> io::Result<ExitStatus>,
) -> io::Result<bool> {
    // Held over the trial, so that jobs that start together get one answer.
    let mut known = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(known) = *known {
        return Ok(known);
    }
    let answer = verdict(trial()?)?;
    if !answer {
        tracing::warn!("this host refuses private job mounts, so jobs run on the host's own paths");
    }
    *known = Some(answer);
    Ok(answer)
}

/// The exit status of a trial whose mounts were refused.
const REFUSED: i32 = 77;

/// Makes the mounts of a job, one bind of a directory that every host has, in a child that
/// ends before it runs a program. The child says itself whether they were refused, so an
/// error on the way to it is none.
fn trial() -> io::Result<ExitStatus> {
    let mut mounts = Mounts::default();
    mounts.add("/usr", "trial")?;
    let mut setup = mounts.setup("/")?;
    // SAFETY: setup prepares all storage before fork. The child uses only
    // raw syscalls and errno handling, returning an exit code or raw errno.
    unsafe { super::launch::trial_mounts(move || trial_status(setup())) }
}

fn trial_status(result: Result<(), SetupError>) -> io::Result<i32> {
    match result {
        Ok(()) => Ok(0),
        // A zero namespace limit or a kernel without user namespaces.
        Err(SetupError::Unshare(e))
            if matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EINVAL)) =>
        {
            Ok(REFUSED)
        }
        Err(SetupError::Unshare(e) | SetupError::Mount(e))
            if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EACCES)) =>
        {
            Ok(REFUSED)
        }
        Err(SetupError::Unshare(e) | SetupError::Mount(e)) => Err(e),
    }
}

fn verdict(exit: ExitStatus) -> io::Result<bool> {
    match exit.code() {
        Some(0) => Ok(true),
        Some(REFUSED) => Ok(false),
        _ => Err(io::Error::other(format!(
            "the trial of the job mounts ended with {exit}"
        ))),
    }
}

fn check(result: i32) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn mapping(path: &CStr, bytes: &[u8]) -> io::Result<()> {
    // SAFETY: path is terminated and bytes are live for the single write.
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        check(fd)?;
        let n = libc::write(fd, bytes.as_ptr().cast(), bytes.len());
        let result = check(n as i32);
        libc::close(fd);
        result?;
        if n as usize != bytes.len() {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
    }
    Ok(())
}

/// Translate before parsers read the log. Retain only a possible partial
/// prefix across reads, including when the diagnostic is not UTF-8.
pub(super) struct Log<W> {
    file: W,
    mounts: Mounts,
    pending: Vec<u8>,
}

impl<W: Write> Log<W> {
    pub fn new(file: W, mounts: Mounts) -> Self {
        Self {
            file,
            mounts,
            pending: Vec::new(),
        }
    }

    fn drain(&mut self, end: bool) -> io::Result<()> {
        let bytes = &self.pending;
        let mut start = 0;
        let mut pos = 0;
        while let Some(offset) = bytes[pos..].iter().position(|&b| b == b'/') {
            pos += offset;
            let tail = &bytes[pos..];
            let mut partial = false;
            let found = self.mounts.binds.iter().find(|bind| {
                let guest = bind.guest.as_bytes();
                partial |= guest.starts_with(tail);
                tail.strip_prefix(guest).is_some_and(|suffix| {
                    suffix
                        .first()
                        .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
                })
            });
            if partial && !end {
                self.file.write_all(&bytes[start..pos])?;
                self.pending.drain(..pos);
                return Ok(());
            }
            if let Some(bind) = found {
                self.file.write_all(&bytes[start..pos])?;
                self.file.write_all(bind.host.as_bytes())?;
                pos += bind.guest.as_bytes().len();
                start = pos;
            } else {
                pos += 1;
            }
        }
        self.file.write_all(&bytes[start..])?;
        self.pending.clear();
        Ok(())
    }
}

impl<W: Write> Write for Log<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(bytes);
        self.drain(false)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.drain(true)?;
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn add(mounts: &mut Mounts, host: &str, name: &str) -> io::Result<()> {
        mounts.add_resolved(host, name, Path::new(host))
    }

    fn job() -> Mounts {
        let mut mounts = Mounts::default();
        add(&mut mounts, "/work/job 1/src", "src").unwrap();
        add(&mut mounts, "/work/job 1/build", "build").unwrap();
        add(&mut mounts, "/sdk", "HGL_SDK_MAIN").unwrap();
        add(&mut mounts, "/sdk/deps", "HGL_SDK_DEPS").unwrap();
        mounts
    }

    #[test]
    fn resolved_sources_must_survive_the_private_tmpfs() {
        for target in ["/mnt", "/mnt/test-sdk-target", "/mnt/hgl-builder", "/"] {
            let error = Mounts::default()
                .add_resolved("/alias", "src", Path::new(target))
                .unwrap_err();
            assert!(error.to_string().contains(target), "{error}");
        }
        Mounts::default()
            .add_resolved("/alias", "src", Path::new("/mnt-other"))
            .unwrap();
    }

    #[test]
    fn unavailable_namespaces_refuse_private_mounts() {
        for errno in [libc::ENOSPC, libc::EINVAL] {
            let error = || io::Error::from_raw_os_error(errno);
            assert_eq!(
                trial_status(Err(SetupError::Unshare(error()))).unwrap(),
                REFUSED
            );
            let err = trial_status(Err(SetupError::Mount(error()))).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(errno));
        }
    }

    #[test]
    fn trial_errors_leave_the_next_job_free_to_try_again() {
        let cache = Mutex::new(None);
        let err = decide(&cache, || Err(io::Error::from_raw_os_error(libc::EAGAIN))).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EAGAIN));
        assert_eq!(*cache.lock().unwrap(), None);
        let err = decide(&cache, || Ok(ExitStatus::from_raw(libc::SIGKILL))).unwrap_err();
        assert!(err.to_string().contains("signal: 9"), "{err}");
        assert!(decide(&cache, || Ok(ExitStatus::from_raw(0))).unwrap());
        assert!(decide(&cache, || panic!("repeated successful trial")).unwrap());

        let cache = Mutex::new(None);
        let refused = ExitStatus::from_raw(REFUSED << 8);
        assert!(!decide(&cache, || Ok(refused)).unwrap());
        assert!(!decide(&cache, || panic!("repeated refusal")).unwrap());
    }

    crate::integration_items!("src_exec_mounts_tests.rs");

    #[test]
    fn sdk_namespace_tracks_targets_across_jobs_and_aliases() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["one", "two", "v1", "v2"] {
            std::fs::create_dir(root.join(sub)).unwrap();
        }
        let alias = root.join("extra");
        let namespace = |job: &str, sdk: &Path| {
            let ws = Workspace {
                src: root.join(job).display().to_string(),
                build: root.join(job).display().to_string(),
                tmp: String::new(),
                job: Some(job.into()),
                clone: None,
                base_sha: None,
                slot: true,
            };
            let extra = ("extra".into(), sdk.display().to_string());
            let mounts = Mounts::new(&ws, std::iter::once(extra)).unwrap();
            let mut env = [("CCACHE_NAMESPACE".into(), "repo:mode:tag:commit".into())];
            mounts.map_environment(&mut env);
            assert!(env[0].1.starts_with("repo:mode:tag:commit:sdks:"));
            env[0].1.clone()
        };
        symlink(root.join("v1"), &alias).unwrap();
        let first = namespace("one", &alias);
        assert_eq!(first, namespace("two", &root.join("v1")));
        std::fs::remove_file(&alias).unwrap();
        symlink(root.join("v2"), &alias).unwrap();
        assert_ne!(first, namespace("two", &alias));
    }

    #[test]
    fn a_job_without_mounts_keeps_its_paths() {
        let none = Mounts::default();
        assert_eq!(none.translate("-I/work/job 1/src"), "-I/work/job 1/src");
    }

    #[test]
    fn expanded_paths_and_nested_sdk_prefixes() {
        let mut mounts = job();
        mounts.longest_first();
        assert_eq!(
            mounts.translate("-I/work/job 1/src/lib -L/sdk/deps/lib:/sdk/bin:/sdk2"),
            "-I/mnt/hgl/src/lib -L/mnt/hgl/HGL_SDK_DEPS/lib:/mnt/hgl/HGL_SDK_MAIN/bin:/sdk2"
        );
        assert_eq!(
            mounts.translate("/work/job 1/build/ccache"),
            "/mnt/hgl/build/ccache"
        );
    }

    #[test]
    fn translate_only_path_starts_and_handle_lists() {
        let mounts = job();
        let unrelated = "/opt/project/sdk/lib https://example.com/sdk/api /sdk-old";
        assert_eq!(mounts.translate(unrelated), unrelated);
        assert_eq!(
            mounts.translate("-DCMAKE_PREFIX_PATH=/sdk;/sdk/lib -Wl,-rpath,/sdk,-z,now"),
            "-DCMAKE_PREFIX_PATH=/mnt/hgl/HGL_SDK_MAIN;/mnt/hgl/HGL_SDK_MAIN/lib -Wl,-rpath,/mnt/hgl/HGL_SDK_MAIN,-z,now"
        );
    }

    #[test]
    fn sdk_names_must_be_distinct_after_normalization() {
        let mut mounts = job();
        add(&mut mounts, "/one", &crate::recipe::sdk_var("foo-bar")).unwrap();
        let error = add(&mut mounts, "/two", &crate::recipe::sdk_var("foo_bar")).unwrap_err();
        assert!(error.to_string().contains("/mnt/hgl/HGL_SDK_FOO_BAR"));
    }

    #[test]
    fn failure_paths_survive_every_pipe_boundary() {
        let input = b"\xff/mnt/hgl/src/x.cc:3: /mnt/hgl/build/a\n/mnt/hgl/HGL_SDK_DEPS";
        for i in 0..=input.len() {
            let mut result = Vec::new();
            let mut log = Log::new(&mut result, job());
            log.write_all(&input[..i]).unwrap();
            log.write_all(&input[i..]).unwrap();
            log.flush().unwrap();
            assert_eq!(
                result,
                b"\xff/work/job 1/src/x.cc:3: /work/job 1/build/a\n/sdk/deps"
            );
        }
    }
}
