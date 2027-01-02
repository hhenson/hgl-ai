#[cfg(unix)]
pub mod apple;
mod diagnostic;
#[cfg_attr(windows, path = "windows.rs")]
pub mod launch;
pub mod local;
#[cfg(unix)]
pub mod own;
#[cfg(windows)]
pub mod own {
    pub fn running() -> std::io::Result<std::fs::File> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        std::fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(std::env::current_exe()?)
    }
}
#[cfg(unix)]
pub mod record;
#[cfg(unix)]
pub mod share;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::build::Platform;
/// A request to stop: hooks run once, at [`Cancel::cancel`] or at once when added after it.
#[derive(Clone, Default)]
pub struct Cancel(Arc<Mutex<CancelState>>, Option<Arc<Mutex<CancelState>>>);

/// Whether a run may start one more step.
pub(crate) trait Launches: Send + Sync {
    /// Wait until it is known whether the run goes on, or `step` is stopped. It can take long.
    fn goes_on(&self, step: &Cancel) -> bool;
    /// Just before a step starts, when its time already counts, so this waits for nothing.
    /// It is held until the step can be stopped. `None`: somebody is trying to end the run,
    /// and [`Self::goes_on`] waits for what comes of it.
    fn hold(&self) -> std::io::Result<Option<Box<dyn Send>>>;
}

#[derive(Default)]
struct CancelState {
    cancelled: bool,
    launches: Option<Arc<dyn Launches>>,
    next: u64,
    hooks: Vec<(u64, Box<dyn Fn() + Send>)>,
}

/// Removes its hook when dropped.
pub struct Hook {
    cancel: Cancel,
    id: u64,
}

impl Drop for Hook {
    fn drop(&mut self) {
        let mut s = self.cancel.0.lock().unwrap_or_else(|e| e.into_inner());
        s.hooks.retain(|(i, _)| *i != self.id);
    }
}

impl Cancel {
    pub fn cancel(&self) {
        let run_hooks = self.begin_cancel();
        run_hooks();
    }

    /// Close the launch gate before sending the verdict. Run hooks after
    /// releasing the coordinator lock since a hook may block.
    pub(crate) fn begin_cancel(&self) -> impl FnOnce() + use<> {
        let hooks = {
            let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
            s.cancelled = true;
            std::mem::take(&mut s.hooks)
        };
        move || {
            for (_, h) in hooks {
                h();
            }
        }
    }

    /// The same request (a clone of it).
    pub fn same(&self, other: &Cancel) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn is_cancelled(&self) -> bool {
        self.1
            .as_ref()
            .is_some_and(|build| build.lock().unwrap_or_else(|e| e.into_inner()).cancelled)
            || self.0.lock().unwrap_or_else(|e| e.into_inner()).cancelled
    }

    /// The scheduler forwards build stops to the child, but an earlier hook
    /// may still be running. Consult the original decision at launch, too.
    pub(crate) fn for_worker(&self, build: &Cancel) -> Self {
        if self.same(build) {
            self.clone()
        } else {
            Self(self.0.clone(), Some(build.0.clone()))
        }
    }

    pub(crate) fn set_launches(&self, launches: impl Launches + 'static) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        s.launches = Some(Arc::new(launches));
    }

    fn launches(&self) -> Option<Arc<dyn Launches>> {
        let run = self.1.as_ref().unwrap_or(&self.0);
        let run = run.lock().unwrap_or_else(|e| e.into_inner());
        run.launches.clone()
    }

    /// The run is over: its other steps stop too. A step that was stopped alone ends no run.
    fn end_run(&self) {
        if !self.is_cancelled() {
            let run = self.1.as_ref().unwrap_or(&self.0);
            Cancel(run.clone(), None).cancel();
        }
    }

    /// Wait for whether the run goes on. Ask before the time of a step counts, and with no
    /// lock held: this can take long. The launch itself looks once more.
    pub(crate) fn goes_on(&self) -> bool {
        if self.launches().is_some_and(|l| !l.goes_on(self)) {
            self.end_run();
        }
        !self.is_cancelled()
    }

    /// Serialize the final spawn and stop-hook registration with cancellation.
    /// Do setup before this call and wait for the child only after it returns. `None` without
    /// a cancel: ask [`Self::goes_on`] again, and then make the step ready anew, with all of
    /// its time.
    pub(crate) fn launch<T, E, F: Fn() + Send + 'static>(
        &self,
        start: impl FnOnce() -> Result<(T, F), E>,
    ) -> Result<Option<(T, Hook)>, E> {
        let _held = match self.launches().map(|l| l.hold()) {
            None => None,
            Some(Ok(Some(held))) => Some(held),
            Some(Ok(None)) => return Ok(None),
            Some(Err(e)) => {
                tracing::warn!(%e, "a step is held back: cannot see whether its run goes on");
                return Ok(None);
            }
        };
        // Always take the build lock first. Both decisions stay fenced until
        // the child is registered, even before the forwarding hook fires.
        let build = self
            .1
            .as_ref()
            .map(|b| b.lock().unwrap_or_else(|e| e.into_inner()));
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if s.cancelled || build.as_ref().is_some_and(|b| b.cancelled) {
            return Ok(None);
        }
        let (child, stop) = start()?;
        let id = s.next;
        s.next += 1;
        s.hooks.push((id, Box::new(stop)));
        Ok(Some((
            child,
            Hook {
                cancel: self.clone(),
                id,
            },
        )))
    }

    pub fn hook(&self, f: impl Fn() + Send + 'static) -> Hook {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let id = s.next;
        s.next += 1;
        if s.cancelled {
            drop(s);
            f();
        } else {
            s.hooks.push((id, Box::new(f)));
        }
        Hook {
            cancel: self.clone(),
            id,
        }
    }
}

/// Where a build runs: paths on the executor's host (`/`-separated).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub src: String,
    pub build: String,
    pub tmp: String,
}

/// `path` as a step gets it. Windows gives a canonical path as `\\?\C:\...`, in which `/` is
/// no separator, so nothing could be joined to it as recipes and most programs do. A program
/// that takes long paths takes them in the plain form too, as the tester itself does.
pub(crate) fn step_path(path: &Path) -> String {
    let text = path.display().to_string();
    #[cfg(windows)]
    if let Some(std::path::Component::Prefix(p)) = path.components().next()
        && matches!(p.kind(), std::path::Prefix::VerbatimDisk(_))
    {
        return text[r"\\?\".len()..].to_owned();
    }
    text
}

impl Workspace {
    pub(crate) fn of(src: &Path, build: &Path, tmp: &Path) -> Self {
        Self {
            src: step_path(src),
            build: step_path(build),
            tmp: step_path(tmp),
        }
    }
    /// `text` with every path below this workspace moved to the same place in `to`.
    pub(crate) fn rebase(&self, to: &Self, text: &str) -> String {
        let mut out = text.to_owned();
        for (from, to) in [(&self.src, &to.src), (&self.build, &to.build)] {
            if from == to {
                continue;
            }
            let mut parts = out.split(from.as_str());
            let mut moved = parts.next().unwrap_or_default().to_owned();
            for part in parts {
                // A longer name that starts the same is another path.
                let whole = !part.starts_with(|c: char| c.is_alphanumeric() || "._-".contains(c));
                moved.push_str(if whole { to } else { from });
                moved.push_str(part);
            }
            out = moved;
        }
        out
    }
}

/// Short, unique within this plan, including on case-insensitive hosts.
pub(crate) fn step_tmp(root: &str, index: usize) -> String {
    Path::new(root)
        .join(format!("s{index}"))
        .display()
        .to_string()
}
/// The `HOME` of the step whose `TMPDIR` is `scratch`: beside it, so both start empty.
pub(crate) fn step_home(scratch: &str) -> String {
    format!("{scratch}.home")
}
/// Why no command may start, as one value: a reader never sees the change from one reason
/// to another as none.
#[derive(Debug, Clone)]
pub struct Fence {
    up: Arc<Mutex<Up>>,
    changed: Arc<tokio::sync::watch::Sender<u64>>,
    #[cfg(all(test, unix))]
    looks: Arc<tokio::sync::watch::Sender<u64>>,
}

impl Default for Fence {
    fn default() -> Self {
        Self {
            up: Default::default(),
            changed: Arc::new(tokio::sync::watch::Sender::new(0)),
            #[cfg(all(test, unix))]
            looks: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Up {
    /// A command may still run, and nothing here can prove that it ended.
    unproven: bool,
    /// A command lost its result here; recovery has not yet settled it.
    pending: bool,
    /// The last look at what other testers left failed. The next one can lift this.
    unseen: bool,
}

/// The reason that counts where there are several: an unproven command first, then an
/// unreadable record directory, then a local loss awaiting recovery.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Why {
    Unproven,
    Pending,
    Unseen,
}

impl Why {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Unproven => launch::RECOVERY,
            Self::Pending => "a cap ended without its result; waiting for cap recovery",
            Self::Unseen => {
                "the launch records of an earlier tester cannot be read: no test starts until they can"
            }
        }
    }
}

impl Up {
    fn why(self) -> Option<Why> {
        match self {
            Up { unproven: true, .. } => Some(Why::Unproven),
            Up { unseen: true, .. } => Some(Why::Unseen),
            Up { pending: true, .. } => Some(Why::Pending),
            _ => None,
        }
    }
}

impl Fence {
    fn change(&self, always_notify: bool, change: impl FnOnce(&mut Up)) {
        let mut up = self.up.lock().unwrap();
        let before = up.why();
        change(&mut up);
        let after = up.why();
        if always_notify || after != before {
            self.changed.send_modify(|n| *n += 1);
        }
    }
    pub fn why(&self) -> Option<Why> {
        self.up.lock().unwrap().why()
    }
    pub fn is_up(&self) -> bool {
        self.why().is_some()
    }
    #[cfg(unix)]
    pub(crate) fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changed.subscribe()
    }
    #[cfg(all(test, unix))]
    pub(crate) fn looks(&self) -> tokio::sync::watch::Receiver<u64> {
        self.looks.subscribe()
    }
    /// Do `start` unless a command may not start. The fence cannot go up before it is done.
    pub fn permit<T>(&self, start: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let up = self.up.lock().unwrap();
        match up.why() {
            Some(why) => Err(io::Error::other(why.text())),
            None => start(),
        }
    }
    pub fn raise(&self) {
        self.change(true, |up| {
            up.unproven = true;
            up.pending = false;
        });
    }
    /// A command lost its result here and was handed to recovery under the records lock.
    /// Recovery clears this if the saved cap result proves exit, or raises `Unproven`.
    pub fn mark_pending(&self) {
        self.change(true, |up| up.pending = true);
    }
    /// After a look with the root alone: nothing else counts.
    pub fn reset(&self, unproven: bool) {
        self.change(false, |up| {
            *up = Up {
                unproven,
                pending: false,
                unseen: false,
            }
        });
    }
    /// After a look beside live testers: whether it found an `unproven` command, or `None`
    /// where it failed. It lifts `pending` and `unseen` when clear, and never lifts what is
    /// already `unproven`.
    pub fn look(&self, unproven: Option<bool>) {
        self.change(false, |up| {
            up.unseen = unproven.is_none();
            if let Some(bad) = unproven {
                up.pending = false;
                up.unproven |= bad;
            }
        });
        #[cfg(all(test, unix))]
        self.looks.send_modify(|n| *n += 1);
    }
}

#[test]
fn a_fence_goes_from_unseen_to_unproven_in_one_step_and_stays() {
    let fence = Fence::default();
    fence.mark_pending();
    assert_eq!(fence.why(), Some(Why::Pending));
    fence.look(Some(false));
    assert!(!fence.is_up());
    fence.mark_pending();
    fence.look(None);
    assert_eq!(fence.why(), Some(Why::Unseen));
    fence.look(Some(false));
    assert!(!fence.is_up());
    fence.look(None);
    fence.look(Some(true));
    assert_eq!(fence.why(), Some(Why::Unproven));
    fence.look(None);
    fence.look(Some(false));
    assert_eq!(fence.why(), Some(Why::Unproven));
    fence.reset(false);
    assert!(!fence.is_up());
}

#[test]
fn a_fence_cannot_go_up_between_its_check_and_the_permit() {
    let fence = Fence::default();
    let held = || Ok(fence.up.try_lock().is_err());
    assert!(fence.permit(held).unwrap());
    fence.look(None);
    let refused = fence.permit(|| -> io::Result<()> { panic!("a permit") });
    assert_eq!(refused.unwrap_err().to_string(), Why::Unseen.text());
}

/// If supervision is lost, cleanup waits for takeover to prove the cap ended.
#[derive(Debug)]
pub struct ResourceDir {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) fenced: Fence,
}

impl ResourceDir {
    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for ResourceDir {
    fn drop(&mut self) {
        if self.fenced.is_up() {
            self.dir.disable_cleanup(true);
        }
    }
}

/// Clones keep the directory alive through repetitions and retries.
#[derive(Debug, Clone)]
pub struct Resource {
    pub record: crate::build::ResourceUse,
    pub directory: Option<Arc<ResourceDir>>,
}

/// One step to run.
#[derive(Debug, Clone)]
pub struct StepSpec {
    /// The last packed command alone supplies a named finding's parser input.
    #[cfg(unix)]
    pub(crate) final_output_only: bool,
    #[cfg(unix)]
    pub(crate) reuse: Option<std::sync::Arc<crate::lane::reuse::View>>,
    /// Remaining bytes in this suite’s retained output.
    pub log_budget: u64,
    /// Apply the kill limit to the recorded step slice and its nested scopes.
    pub limit_slice: bool,
    /// Verify and drain the per-step macOS profile before releasing the permit.
    pub track_profile: bool,
    /// The native executor publishes the slice name here for live RSS accounting.
    pub slice: Option<crate::driver::SliceRegistration>,
    /// A supervisor-prepared directory on the execution host. Internal preflight
    /// commands keep their executor's own temporary directory.
    pub scratch: Option<String>,
    /// Every step this one is declared to build on, in recipe order.
    pub after: Vec<String>,
    pub name: String,
    pub script: String,
    /// Relative to the checkout.
    pub cwd: String,
    pub env: Vec<(String, String)>,
    /// The programs that the step needs: how its reason names the need, and the program.
    pub tools: Vec<(String, String)>,
    pub mem_bytes: u64,
    pub time: Duration,
    /// A per-process address-space limit where the cap uses one (off for sanitizers).
    pub address_limit: bool,
    /// The pool admitted this step, so its cap takes no share of the host.
    pub pooled: bool,
    /// Named Unix sockets below `scratch`.
    pub sockets: bool,
    /// Pseudo-terminals, on Linux every one of the account.
    pub terminal: bool,
    /// The SDKs that the step needs, by name: it may read them.
    pub sdks: Vec<String>,
    pub resources: Vec<Resource>,
    /// Allow debugging within the same sandbox for a profiled macOS step.
    pub macos_debug: bool,
}

/// How a step ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepRun {
    /// Set only when the process launch succeeds.
    pub launched: Option<std::time::Instant>,
    pub exit: Option<i32>,
    pub wall: Duration,
    pub cpu: Option<Duration>,
    pub peak: Option<u64>,
    pub cap: Option<u64>,
    /// `memory` or `time`.
    pub limit: Option<&'static str>,
    pub stopped: bool,
    /// Nothing of it ran, as somebody was trying to end its run: see [`until_let`].
    pub held_back: bool,
    /// The supervisor could not retain the complete parser input.
    pub output_incomplete: bool,
    /// Bytes of child output written to the step log before any supervisor
    /// stop/limit diagnostic was appended; `None` when the whole log is child output.
    pub parsed_bytes: Option<u64>,
    /// The connection dropped or step supervision failed. The lane must recover.
    pub unreachable: bool,
    /// It could not start.
    pub error: Option<String>,
    /// It could not start because of this path of its workspace, relative to the pack, and
    /// the cause.
    pub unfit: Option<(PathBuf, String)>,
    /// It could not start because `run` names what the pack does not have. That is the
    /// change's own fault, and the same on every host and at every try.
    pub absent: bool,
    /// The packed launcher did not confirm starting the last command.
    /// Earlier commands can still have an exit status for ordinary runs.
    pub packed_final_missing: bool,
    /// It did not start because this host lacks a program that it needs, which `error`
    /// names. As with a blocked tool, that stops no other step.
    pub blocked: bool,
}

/// Make a step ready with `run` until it is not held back. Each time waits for what it was
/// held back for before the time of the step counts.
pub(crate) fn until_let(cancel: &Cancel, mut run: impl FnMut() -> StepRun) -> StepRun {
    loop {
        let mut ran = run();
        if ran.held_back && !cancel.is_cancelled() {
            continue;
        }
        ran.stopped |= std::mem::take(&mut ran.held_back);
        return ran;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    Unreachable(String),
    Failed(String),
}
/// File identity and content version survive rename and hard-link creation.
pub type FileVersion = (u64, u64, u64, i64, i64);

#[derive(Default)]
pub struct ArtifactVersions {
    pub files: std::collections::BTreeMap<FileVersion, Seen>,
}

impl ArtifactVersions {
    /// Files that are no reports are artifacts of the attempt that finds them, too.
    pub fn hand_on_others(&mut self) {
        for seen in self.files.values_mut() {
            seen.others = Others::Due;
        }
    }
}

pub struct Seen {
    /// Every name that it had before the attempt, or the one it was collected by. A
    /// name that is not here is an alias, which cannot be counted as fresh output.
    pub paths: std::collections::BTreeSet<PathBuf>,
    pub others: Others,
    /// Of the bytes copied, if they were. A program can write other bytes of
    /// one length and put the time back, so the version alone proves nothing.
    pub digest: Option<[u8; 32]>,
    /// The bytes were compared after the attempt, by one of the names, and are the same.
    pub unchanged: bool,
}

/// What becomes of the names of a [`Seen`] file that are no reports.
pub enum Others {
    /// They are judged as a report is.
    Seen,
    /// One of them is an artifact.
    Due,
    /// It was collected by this name.
    Kept(PathBuf),
}

pub struct ArtifactTarget<'a> {
    /// List what is there before an attempt, with all its names.
    pub before: bool,
    pub dir: &'a Path,
    pub seen: &'a mut ArtifactVersions,
    pub limit: ArtifactLimit,
}
#[derive(Default)]
pub struct Collected {
    /// Complete copies and their original byte counts.
    pub files: Vec<(PathBuf, u64)>,
    pub reports_incomplete: bool,
    /// The files that match and were not kept, each with the reason.
    pub left_out: Vec<String>,
}
impl Collected {
    /// The first of the files that were left out, and how many more.
    pub fn why(&self) -> Option<String> {
        const SHOWN: usize = 3;
        let shown = self.left_out.get(..SHOWN).unwrap_or(&self.left_out);
        let more = match self.left_out.len() - shown.len() {
            0 => String::new(),
            n => format!("; and {n} more"),
        };
        (!shown.is_empty()).then(|| format!("{}{more}", shown.join("; ")))
    }
}

pub trait Executor: Send + Sync {
    /// `local`, `container` or `ssh`.
    fn kind(&self) -> &'static str;
    fn image_digest(&self) -> Option<&str> {
        None
    }
    fn platform(&self) -> Platform;
    /// The prefix of SDK `name` on the executor's host, if configured.
    fn sdk(&self, name: &str) -> Option<String>;
    /// Every SDK configured on the executor's host, by name: steps see them all
    /// (`HGL_SDK_<NAME>`); `needs` only requires one.
    fn sdk_names(&self) -> Vec<String>;
    fn has_tool(&self, tool: &str) -> Result<bool, HostError>;
    /// Why an installed `tool:` cannot run where steps do, such as a sandbox that denies
    /// what it writes (hgl-ai#1842). Its step is not run; the other steps still are.
    /// A probe writes to `log`, is bounded in time and ends when `cancel` fires.
    /// `env` is the step's own, whose `PATH` it searches.
    fn tool_blocked(
        &self,
        _tool: &str,
        _env: &[(String, String)],
        _log: &Path,
        _cancel: &Cancel,
    ) -> Option<String> {
        None
    }
    fn prepare_step_dirs(&self, ws: &Workspace, _indices: &[usize]) -> Result<String, HostError> {
        Ok(ws.tmp.clone())
    }
    /// Why a failure of a step with the output `log` is the host's: its scratch had no room.
    fn no_room(&self, _log: &[u8]) -> Option<String> {
        None
    }
    /// Give an attempt of `step` its workspace: the checkout with the changes of
    /// the steps it is declared to build on, and of no other step or attempt.
    fn attempt(
        &self,
        ws: &Workspace,
        _step: &StepSpec,
        _cancel: &Cancel,
    ) -> Result<Workspace, HostError> {
        Ok(ws.clone())
    }
    /// The last attempt of `step` is over. `keep` its changes for a step that
    /// builds on it. Return true only for a verified empty change set.
    fn settle(&self, _step: &StepSpec, _keep: bool) -> bool {
        false
    }
    /// Why no host can start `script`, the `run` of a step, whatever the pack has.
    fn check_command(&self, _script: &str) -> Result<(), String> {
        Ok(())
    }
    /// Run one step, its stdout and stderr together in `log` (a local file).
    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun;
    /// Copy the files matching `patterns` (relative to the step's `cwd`; `$VAR` from
    /// `env`) into `dest`, stopping at `cancel`; returns the copies.
    fn collect(
        &self,
        ws: &Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        target: ArtifactTarget<'_>,
        cancel: &Cancel,
    ) -> Collected;
    fn verify_retry(&self) -> bool {
        true
    }
}
pub fn expand_vars(s: &str, env: &[(String, String)]) -> String {
    expand(s, env, false).unwrap()
}

pub(crate) fn step_value(s: &str, env: &[(String, String)]) -> Option<String> {
    expand(s, env, true)
}

fn expand(s: &str, env: &[(String, String)], step: bool) -> Option<String> {
    let get = |k: &str| {
        env.iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    };
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let (name, used) = if let Some(b) = after.strip_prefix('{') {
            match b.find('}') {
                Some(e) => (&b[..e], e + 2),
                None => ("", 0),
            }
        } else {
            let e = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..e], e)
        };
        match (name.is_empty(), get(name)) {
            (false, Some(v)) => {
                out.push_str(&v);
                rest = &after[used..];
            }
            (_, None)
                if step && (name.starts_with("HGL_AI_RESOURCE_") || name == "HGL_AI_REUSE_DIR") =>
            {
                return None;
            }
            _ => {
                out.push('$');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    Some(out)
}

/// `*` and `?` within one path segment.
pub fn wildcard(pattern: &str, name: impl AsRef<[u8]>) -> bool {
    fn go(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => go(&p[1..], n) || (!n.is_empty() && go(p, &n[1..])),
            (Some(b'?'), Some(_)) => go(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => go(&p[1..], &n[1..]),
            _ => false,
        }
    }
    go(pattern.as_bytes(), name.as_ref())
}

/// The bytes of the files kept of one step (`step_artifacts_mib`).
#[derive(Debug, Clone, Copy)]
pub struct ArtifactLimit(pub u64);
impl Default for ArtifactLimit {
    fn default() -> Self {
        crate::config::Figures::default().step_artifacts()
    }
}
/// The most files kept of one step.
pub const ARTIFACT_FILES: usize = 100;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vars_and_wildcards() {
        let env = vec![("B".to_string(), "/b".to_string())];
        assert_eq!(expand_vars("$B/x.xml", &env), "/b/x.xml");
        assert_eq!(expand_vars("${B}x/$NONE", &env), "/bx/$NONE");
        assert_eq!(expand_vars("a$", &env), "a$");
        assert!(wildcard("*.xml", "ctest.xml"));
        assert!(wildcard("t?st-*.xml", "test-1.xml"));
        assert!(!wildcard("*.xml", "ctest.xml.bak"));
    }

    #[test]
    fn unset_resources_omit_the_whole_entry_only_for_step_values() {
        let env = vec![("HGL_AI_RESOURCE_LIB".into(), "kept".into())];
        assert_eq!(
            step_value("${HGL_AI_RESOURCE_LIB}/$OTHER", &env).unwrap(),
            "kept/$OTHER"
        );
        assert_eq!(
            step_value("$HGL_AI_RESOURCE_LIB:$HGL_AI_RESOURCE_X", &env),
            None
        );
        assert_eq!(step_value("${HGL_AI_RESOURCE_X}", &env), None);
        assert_eq!(step_value("${HGL_AI_REUSE_DIR}", &env), None);
        assert_eq!(step_value("$HGL_AI_REUSE_DIR/sub", &env), None);
        assert_eq!(
            expand_vars("$HGL_AI_RESOURCE_X", &env),
            "$HGL_AI_RESOURCE_X"
        );
        assert_eq!(
            expand_vars("${HGL_AI_REUSE_DIR}", &env),
            "${HGL_AI_REUSE_DIR}"
        );
    }

    #[test]
    fn a_step_environment_follows_its_workspace() {
        let ws = |src: &str, build: &str| Workspace {
            src: src.into(),
            build: build.into(),
            tmp: "/t".into(),
        };
        let from = ws("/r/pack", "/r/out");
        let to = ws("/r/s0/pack", "/r/s0/out");
        assert_eq!(
            from.rebase(&to, "/r/out/bin:/r/pack:/r/pack/a:/r/outer:/usr/bin"),
            "/r/s0/out/bin:/r/s0/pack:/r/s0/pack/a:/r/outer:/usr/bin"
        );
        assert_eq!(from.rebase(&from, "/r/out"), "/r/out");
    }

    #[test]
    fn cancel_hooks() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let c = Cancel::default();
        let n = Arc::new(AtomicU32::new(0));
        let n2 = n.clone();
        let h = c.hook(move || {
            n2.fetch_add(1, Ordering::SeqCst);
        });
        let n3 = n.clone();
        let gone = c.hook(move || {
            n3.fetch_add(10, Ordering::SeqCst);
        });
        drop(gone);
        c.cancel();
        c.cancel();
        assert_eq!(n.load(Ordering::SeqCst), 1);
        let n4 = n.clone();
        let _late = c.hook(move || {
            n4.fetch_add(100, Ordering::SeqCst);
        });
        assert_eq!(n.load(Ordering::SeqCst), 101);
        drop(h);
    }
}
