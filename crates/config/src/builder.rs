//! `[builder]`: the builder service of this host (docs/build.md §2, §2a). Host-local: a
//! remote's ssh alias and directory never go to the hub or a repository.

use std::collections::BTreeMap;

use crate::figures::{Figures, figure};
use hgl_ai_proto::build::{Platform, RestartWindow, builder_inbox};
use hgl_ai_proto::timer::Cron;
use serde::{Deserialize, Serialize};

/// Tools whose `--version` a builder reports in its record.
pub fn default_toolchains() -> Vec<String> {
    ["git", "cargo", "rustc", "cmake", "ninja", "c++"]
        .map(String::from)
        .to_vec()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Builder {
    /// Pinned manifest for the role container. Set only in its private config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    /// Build this host's own platform (`false`: only drive the remotes).
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub local: bool,
    /// Builds at a time on this host.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub concurrency: u32,
    /// Upper bound on the native lane's step pool. Unset disables the pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_memory_gib: Option<u32>,
    /// Leave this much memory for the host: of MemAvailable on Linux (default
    /// 24 GiB), of physical memory on macOS (default an eighth of it).
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_reserve_gib: Option<u32>,
    /// Headroom above the largest recent passing peak of a step (default 10%).
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_peak_margin_percent: Option<u32>,
    /// After this wait, newer requests stop passing a blocked step (default 120 s).
    /// 0: they always may.
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_backfill_seconds: Option<u32>,
    /// Share of the running steps' summed growth held back on Linux, 0 to 100
    /// (default 25). 100 holds all.
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_growth_percent: Option<u32>,
    /// The newest passing runs whose peaks count (default 10). 0: ask the step's cap.
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_peak_runs: Option<u32>,
    /// A step asking at most this may pass a blocked request that does not fit (default
    /// 1024). 0: none may.
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_small_mib: Option<u32>,
    /// What the steps that passed one hold together at most (default 4096).
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_small_total_mib: Option<u32>,
    /// Hold back at least this share of the largest growth of one step (default 100).
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_growth_largest_percent: Option<u32>,
    /// The fewest jobs of a step whose recipe names none (default 2).
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_min_jobs: Option<u32>,
    /// The most jobs of an SDK preparation (default 4). 0: the build's share of the cores.
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_sdk_jobs: Option<u32>,
    /// The most steps of one build at a time (default 8). 0: no limit.
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_max_parallel: Option<u32>,
    /// The shortest interval of the average idle-core reading (default 2000, macOS 1000).
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_cpu_sample_ms: Option<u32>,
    /// Dispatches this close share one idle-core reading (default 250).
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_cpu_burst_ms: Option<u32>,
    /// How often a waiting build looks again (default 1000).
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_poll_ms: Option<u32>,
    /// macOS: the longest wait between two probes of a serial pool (default 32). 0: none.
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_reprobe_heartbeats: Option<u32>,
    /// macOS: how long a running step may go without a complete process count before it
    /// is stopped and its build restarted (default 60). 0: never stopped for that.
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_census_seconds: Option<u32>,
    /// macOS: how many incomplete process counts in a row of a running step are repeated
    /// at once, before the next ones keep to the ordinary interval (default 8).
    #[serde(default, deserialize_with = "figure")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_census_retries: Option<u32>,
    /// Accepted for older deployments. Recipes now declare safety per step.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parallel_revisions: BTreeMap<String, u64>,
    /// Route seat worktree builds through this host's own builder (one-host-first rollout).
    #[serde(default, skip_serializing_if = "is_no")]
    pub worktree: bool,
    /// Where seats stage worktree snapshot bundles and the builder reads and removes them
    /// (hgl-ai#1926): an absolute directory both users reach, the same in the seat and
    /// builder configurations. Default `<work_root>/snapshots`, which a builder running as
    /// another user cannot reach when `work_root` is under the seat user's private home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_dir: Option<String>,
    /// Maximum retained Cargo intermediates on this builder, in GiB. Zero disables it.
    #[serde(default = "cache_gib", skip_serializing_if = "is_default_cache_gib")]
    pub cargo_cache_gib: u32,
    /// Lane-wide budget for C++ candidates and seeds. Zero disables both.
    #[serde(
        default = "cxx_cache_gib",
        skip_serializing_if = "is_default_cxx_cache_gib"
    )]
    pub cxx_cache_gib: u32,
    /// SDK name to its prefix on this host: `needs = ["sdk:hgraph"]` is met when it is
    /// set, and steps see it as `HGL_SDK_HGRAPH`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sdk: BTreeMap<String, String>,
    #[serde(
        default = "default_toolchains",
        skip_serializing_if = "is_default_toolchains"
    )]
    pub toolchains: Vec<String>,
    /// Hosts this one drives over ssh as a proxy builder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote: Vec<Remote>,
    /// OS user running a separate builder service, when different from the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// The hub credential of this host's builder user (role `builder`), which alone may
    /// write the local build verdicts (docs/build.md BUILD-15); default: the host's own.
    /// Readable only by the OS user that runs `builder run`, never by the agents'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    /// The Rust toolchain a lane provisions as the default of each new toolchain root it
    /// owns (docs/build.md BUILD-19): a channel (`stable`, `1.92.0`, `nightly-YYYY-MM-DD`).
    /// Unset: the default the host's own rustup home names, read once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rust_default: Option<String>,
    /// `false`: this builder builds no Rust (a test rig among them). A lane that owns
    /// its rustup home still owns, replaces and names it to its children, but provisions
    /// nothing in it: a child's rustup finds no default and installs none.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub rust: bool,
    /// Identical non-gate jobs share one execution (docs/build.md BUILD-26, hgl-ai#1662):
    /// a repeat attaches to the running build or takes a recent pass. `false`: every job
    /// runs.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub dedupe: bool,
    /// How long, in hours from its end, a pass answers an identical request (BUILD-26),
    /// at most [`MAX_REUSE_PASS_HOURS`]. Zero: a repeat only attaches to a running build.
    #[serde(
        default = "reuse_pass_hours",
        skip_serializing_if = "is_default_reuse_pass_hours"
    )]
    pub reuse_pass_hours: u32,
}

impl Default for Builder {
    fn default() -> Self {
        Builder {
            local: true,
            image_digest: None,
            concurrency: 1,
            step_memory_gib: None,
            step_reserve_gib: None,
            step_peak_margin_percent: None,
            step_backfill_seconds: None,
            step_growth_percent: None,
            step_peak_runs: None,
            step_small_mib: None,
            step_small_total_mib: None,
            step_growth_largest_percent: None,
            step_min_jobs: None,
            step_sdk_jobs: None,
            step_max_parallel: None,
            step_cpu_sample_ms: None,
            step_cpu_burst_ms: None,
            step_poll_ms: None,
            step_reprobe_heartbeats: None,
            step_census_seconds: None,
            step_census_retries: None,
            parallel_revisions: BTreeMap::new(),
            worktree: false,
            snapshot_dir: None,
            cargo_cache_gib: cache_gib(),
            cxx_cache_gib: cxx_cache_gib(),
            sdk: BTreeMap::new(),
            toolchains: default_toolchains(),
            remote: Vec::new(),
            credential: None,
            user: None,
            rust_default: None,
            rust: true,
            dedupe: true,
            reuse_pass_hours: reuse_pass_hours(),
        }
    }
}

impl Builder {
    pub fn is_default(&self) -> bool {
        *self == Builder::default()
    }
}

/// `[[builder.remote]]`: a host without hgl-ai, built over ssh by this one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    pub platform: Platform,
    /// An alias from the user's ssh configuration.
    pub ssh: String,
    /// The remote's directory for clones and job checkouts (`C:/hgl-ai/work`).
    pub work_dir: String,
    /// `powershell` (Windows) or `sh` (a POSIX remote).
    #[serde(default = "powershell")]
    pub shell: String,
    /// The remote's label (unique in the fleet); default `<host>-<platform>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub concurrency: u32,
    /// Maximum retained Cargo intermediates on this remote, in GiB. Zero disables it.
    #[serde(default = "cache_gib", skip_serializing_if = "is_default_cache_gib")]
    pub cargo_cache_gib: u32,
    /// SDK prefixes on the remote, as `[builder.sdk]` for this host.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sdk: BTreeMap<String, String>,
    /// When this lane stops taking work for a scheduled host restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_window: Option<RemoteRestartWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteRestartWindow {
    pub cron: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz: Option<String>,
    pub drain_before: String,
    pub duration: String,
}

impl RemoteRestartWindow {
    pub fn schedule(&self) -> Result<RestartSchedule, String> {
        let cron = Cron::new(&self.cron, self.tz.as_deref().unwrap_or("UTC"))
            .map_err(|e| e.to_string())?;
        let seconds = |field, value| {
            crate::parse_duration(value)
                .and_then(|d| i64::try_from(d.as_secs()).ok())
                .and_then(chrono::TimeDelta::try_seconds)
                .ok_or_else(|| format!("{field} must be a duration in s, m, h or d"))
        };
        let drain_before = seconds("drain_before", &self.drain_before)?;
        let duration = seconds("duration", &self.duration)?;
        if duration.is_zero() {
            return Err("duration must be positive".into());
        }
        Ok(RestartSchedule {
            cron,
            drain_before,
            duration,
        })
    }
}

pub struct RestartSchedule {
    cron: Cron,
    drain_before: chrono::TimeDelta,
    duration: chrono::TimeDelta,
}

impl RestartSchedule {
    /// A recent remote boot at or after the scheduled start ends this occurrence.
    pub fn window(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        boot: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Option<RestartWindow> {
        let active = |start| {
            let starts_at = chrono::DateTime::from_timestamp(start, 0)?;
            let ends_at = starts_at.checked_add_signed(self.duration)?;
            let drain_at = starts_at.checked_sub_signed(self.drain_before)?;
            (drain_at <= now
                && now < ends_at
                && !boot.is_some_and(|at| starts_at <= at && at <= now))
            .then_some(RestartWindow { starts_at, ends_at })
        };
        self.cron
            .at_or_before(now.timestamp())
            .and_then(active)
            .or_else(|| self.cron.next_after(now.timestamp()).and_then(active))
    }
}

impl Remote {
    pub fn label(&self, host: &str) -> String {
        self.label
            .clone()
            .unwrap_or_else(|| format!("{host}-{}", self.platform))
    }
}

fn yes() -> bool {
    true
}
fn is_yes(b: &bool) -> bool {
    *b
}
fn is_no(b: &bool) -> bool {
    !*b
}
fn one() -> u32 {
    1
}
fn is_one(n: &u32) -> bool {
    *n == 1
}
fn cxx_cache_gib() -> u32 {
    96
}
fn is_default_cxx_cache_gib(n: &u32) -> bool {
    *n == cxx_cache_gib()
}
fn cache_gib() -> u32 {
    32
}
fn is_default_cache_gib(n: &u32) -> bool {
    *n == cache_gib()
}
/// The longest `reuse_pass_hours` (BUILD-26): the builder sweep keeps ended admission
/// records a day beyond it.
pub const MAX_REUSE_PASS_HOURS: u32 = 24;

fn reuse_pass_hours() -> u32 {
    4
}
fn is_default_reuse_pass_hours(n: &u32) -> bool {
    *n == reuse_pass_hours()
}
fn powershell() -> String {
    "powershell".into()
}
fn is_default_toolchains(t: &[String]) -> bool {
    t == default_toolchains().as_slice()
}

fn label_ok(l: &str) -> bool {
    !l.is_empty()
        && !l.starts_with('-')
        && l.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub fn valid_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// An OS account as permission bits see it: its uid and every group id it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub uid: u32,
    pub gids: Vec<u32>,
}

/// Owner, group and permission bits of one existing path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

impl Stat {
    fn grants(&self, who: &Account, bits: u32) -> bool {
        let shift = if who.uid == self.uid {
            6
        } else if who.gids.contains(&self.gid) {
            3
        } else {
            0
        };
        (self.mode >> shift) & bits == bits
    }
}

/// One existing path, not followed: a symlink and its target, a directory and its bits,
/// or anything else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Link(std::path::PathBuf),
    Dir(Stat),
    Other,
}

impl Entry {
    /// `lstat`, and `readlink` for a symlink.
    pub fn of(p: &std::path::Path) -> std::io::Result<Entry> {
        use std::os::unix::fs::MetadataExt as _;
        let m = std::fs::symlink_metadata(p)?;
        if m.file_type().is_symlink() {
            return Ok(Entry::Link(std::fs::read_link(p)?));
        }
        if !m.is_dir() {
            return Ok(Entry::Other);
        }
        Ok(Entry::Dir(Stat {
            uid: m.uid(),
            gid: m.gid(),
            mode: m.mode() & 0o7777,
        }))
    }
}

/// Symlinks followed while resolving one path, as the kernel's limit.
const MAX_LINKS: usize = 40;

/// Why the builder account `who` cannot use the snapshot directory `dir` (hgl-ai#1926):
/// it must search every existing directory it passes on the way, symlink targets resolved
/// one component at a time, and, when `dir` exists, write it without a sticky bit it does
/// not own (it removes seat-owned consumed bundles). `dir` is made absent with traversable
/// parents and a writable root by the seat that stages first, so a missing tail needs
/// nothing more. `entry` reads one path unfollowed; `NotFound` ends the existing part.
pub fn snapshot_dir_unreachable(
    dir: &std::path::Path,
    who: &Account,
    entry: impl Fn(&std::path::Path) -> std::io::Result<Entry>,
) -> Option<String> {
    use std::path::{Component, Path, PathBuf};
    if !dir.is_absolute() {
        return Some(format!("{} is not absolute", dir.display()));
    }
    if who.uid == 0 {
        return None;
    }
    let deny = |path: &Path, st: &Stat, what: &str| {
        format!(
            "uid {} cannot {what} {} (owner {}, group {}, mode {:o})",
            who.uid,
            path.display(),
            st.uid,
            st.gid,
            st.mode
        )
    };
    // Still to resolve, next first.
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let push = |rest: &mut Vec<std::ffi::OsString>, p: &Path| {
        for c in p.components().rev() {
            match c {
                Component::Normal(n) => rest.push(n.to_os_string()),
                Component::ParentDir => rest.push("..".into()),
                Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            }
        }
    };
    push(&mut rest, dir);
    // Always a resolved directory: `/`, a directory entry, or a parent of one.
    let mut path = PathBuf::from("/");
    let mut links = 0;
    loop {
        let st = match entry(&path) {
            Ok(Entry::Dir(st)) => st,
            Ok(Entry::Link(_) | Entry::Other) => {
                return Some(format!("{} changed while checked", path.display()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => return Some(format!("cannot inspect {}: {e}", path.display())),
        };
        let Some(name) = rest.pop() else {
            if !st.grants(who, 0o3) {
                return Some(deny(&path, &st, "search and write"));
            }
            if st.mode & 0o1000 != 0 && st.uid != who.uid {
                return Some(deny(
                    &path,
                    &st,
                    "remove seat-owned bundles from the sticky directory",
                ));
            }
            return None;
        };
        if !st.grants(who, 0o1) {
            return Some(deny(&path, &st, "search"));
        }
        if name == ".." {
            path.pop();
            continue;
        }
        let next = path.join(&name);
        match entry(&next) {
            Ok(Entry::Link(target)) => {
                links += 1;
                if links > MAX_LINKS {
                    return Some(format!("too many symlinks under {}", dir.display()));
                }
                if target.is_absolute() {
                    path = PathBuf::from("/");
                }
                push(&mut rest, &target);
            }
            Ok(Entry::Dir(_)) => path = next,
            // The kernel's ENOTDIR: `..` never pops a file.
            Ok(Entry::Other) => return Some(format!("{} is not a directory", next.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => return Some(format!("cannot inspect {}: {e}", next.display())),
        }
    }
}

/// Check `[builder]` for host `host`.
pub fn validate(b: &Builder, host: &str) -> Result<(), String> {
    if let Some(digest) = &b.image_digest
        && (!valid_digest(digest) || !b.local || !b.remote.is_empty() || b.credential.is_none())
    {
        return Err("container builder requires a sha256 manifest digest, a local lane and a private credential".into());
    }
    if b.user.as_ref().is_some_and(|u| {
        u.is_empty()
            || u.starts_with(['-', '.'])
            || !u
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    }) {
        return Err("builder.user must be an OS user name".into());
    }
    if b.snapshot_dir.as_deref().is_some_and(|d| {
        !std::path::Path::new(d).is_absolute()
            || std::path::Path::new(d).components().any(|c| {
                !matches!(
                    c,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )
            })
    }) {
        return Err("builder.snapshot_dir must be an absolute path without `.` or `..`".into());
    }
    if b.concurrency == 0 {
        return Err("builder.concurrency must be at least 1".into());
    }
    if b.reuse_pass_hours > MAX_REUSE_PASS_HOURS {
        return Err(format!(
            "builder.reuse_pass_hours must be at most {MAX_REUSE_PASS_HOURS}"
        ));
    }
    if b.step_memory_gib.is_some()
        && (!b.local || b.image_digest.is_some() || b.step_memory_gib == Some(0))
    {
        return Err(
            "builder.step_memory_gib requires a positive budget on a native local lane".into(),
        );
    }
    if (b.step_reserve_gib.is_some() || Figures::any_set(b)) && b.step_memory_gib.is_none() {
        return Err("the builder.step_* figures require builder.step_memory_gib".into());
    }
    Figures::new(b)?;
    if !b.parallel_revisions.is_empty() && b.step_memory_gib.is_none() {
        return Err("builder.parallel_revisions requires builder.step_memory_gib".into());
    }
    for (repo, rev) in &b.parallel_revisions {
        if hgl_ai_proto::build::check_repo(repo).is_err() || *rev == 0 {
            return Err("builder.parallel_revisions requires repository names and positive imported revisions".into());
        }
    }
    let mut labels = std::collections::BTreeSet::from([host.to_string()]);
    for r in &b.remote {
        let label = r.label(host);
        if !label_ok(&label) || builder_inbox(&label).is_err() {
            return Err(format!(
                "builder.remote label {label:?}: use [a-z0-9-], at most 24 (set `label`)"
            ));
        }
        if !labels.insert(label.clone()) {
            return Err(format!("builder.remote label {label} appears twice"));
        }
        if !matches!(r.shell.as_str(), "powershell" | "sh") {
            return Err(format!(
                "builder.remote {label}: shell {:?}: use powershell or sh",
                r.shell
            ));
        }
        if r.ssh.trim().is_empty() || r.ssh.starts_with('-') || r.ssh.contains(char::is_whitespace)
        {
            return Err(format!(
                "builder.remote {label}: ssh {:?} is not an alias",
                r.ssh
            ));
        }
        if r.work_dir.trim().is_empty() || r.work_dir.contains(['\'', '"', '`', '$', '\n']) {
            return Err(format!(
                "builder.remote {label}: work_dir {:?}: give a plain path",
                r.work_dir
            ));
        }
        if r.concurrency == 0 {
            return Err(format!(
                "builder.remote {label}: concurrency must be at least 1"
            ));
        }
        if let Some(window) = &r.restart_window {
            window
                .schedule()
                .map_err(|e| format!("builder.remote {label} restart_window: {e}"))?;
        }
    }
    for name in b
        .sdk
        .keys()
        .chain(b.remote.iter().flat_map(|r| r.sdk.keys()))
    {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!("builder sdk name {name:?}: use [A-Za-z0-9_-]"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_schedule_drains_ahead_and_ends_on_boot_or_expiry() {
        use chrono::TimeDelta;
        let mut config: RemoteRestartWindow = toml::from_str(
            r#"cron = "0 5 * * 0"
tz = "Asia/Tokyo"
drain_before = "10m"
duration = "30m"
"#,
        )
        .unwrap();
        let schedule = config.schedule().unwrap();
        let start = hgl_ai_proto::parse_stamp("20261205T200000Z").unwrap();
        let lead = start - TimeDelta::minutes(10);
        let end = start + TimeDelta::minutes(30);
        let tick = TimeDelta::seconds(1);
        assert_eq!(schedule.window(lead - tick, None), None);
        let window = schedule.window(lead, None).unwrap();
        assert_eq!(
            window,
            RestartWindow {
                starts_at: start,
                ends_at: end
            }
        );
        assert!(!window.expects_outage(lead));
        assert!(window.expects_outage(start));
        assert_eq!(schedule.window(start, Some(start - tick)), Some(window));
        assert_eq!(schedule.window(start, Some(start + tick)), Some(window));
        assert_eq!(schedule.window(start + tick, Some(start + tick)), None);
        assert_eq!(schedule.window(end, None), None);

        config.duration = "0s".into();
        assert!(config.schedule().is_err());
        config.duration = "1h".into();
        config.tz = Some("invalid zone".into());
        assert!(config.schedule().is_err());
    }

    #[test]
    fn the_builder_must_reach_the_snapshot_dir() {
        use std::collections::BTreeMap;
        use std::path::Path;
        let seat = 1000;
        let builder = Account {
            uid: 1001,
            gids: vec![1001, 2000],
        };
        let node = |uid, gid, mode| Entry::Dir(Stat { uid, gid, mode });
        let link = |to: &str| Entry::Link(to.into());
        let host: BTreeMap<&str, Entry> = BTreeMap::from([
            ("/", node(0, 0, 0o755)),
            ("/home", node(0, 0, 0o755)),
            ("/home/seat", node(seat, seat, 0o700)),
            ("/home/seat/work", node(seat, seat, 0o755)),
            ("/home/seat/work/snapshots", node(seat, seat, 0o777)),
            ("/srv", node(0, 0, 0o755)),
            ("/srv/hgl", node(0, 2000, 0o770)),
            ("/srv/hgl/snapshots", node(seat, 2000, 0o2770)),
            ("/srv/ro", node(0, 0, 0o755)),
            ("/srv/ro/snapshots", node(seat, seat, 0o755)),
            // Sticky: only the directory's owner may remove the seat's bundles.
            ("/srv/sticky", node(0, 0, 0o1777)),
            ("/srv/shared-sticky", node(seat, 2000, 0o3770)),
            ("/srv/own-sticky", node(builder.uid, 2000, 0o3770)),
            // Links into the private home, absolute and relative, and through another link.
            ("/srv/abs", link("/home/seat/work")),
            ("/srv/rel", link("../home/seat/work")),
            ("/srv/hop", link("/srv/abs")),
            ("/srv/ok", link("hgl")),
            ("/srv/loop", link("/srv/loop")),
            // A 0755 file is no directory, whatever its execute bit: `..` cannot pop it.
            ("/srv/hgl/tool", Entry::Other),
            ("/srv/via-file", link("hgl/tool/../snapshots")),
        ]);
        let reach = |dir: &str| {
            snapshot_dir_unreachable(Path::new(dir), &builder, |p| {
                host.get(p.to_str().unwrap())
                    .cloned()
                    .ok_or_else(|| std::io::ErrorKind::NotFound.into())
            })
        };
        let why = reach("/home/seat/work/snapshots").unwrap();
        assert!(why.contains("search /home/seat "), "{why}");
        assert_eq!(reach("/srv/hgl/snapshots"), None, "through its group");
        assert_eq!(reach("/srv/hgl/new/snapshots"), None, "made by the seat");
        assert!(reach("/srv/ro/snapshots").unwrap().contains("write"));
        assert!(reach("/home/seat/x").is_some(), "the private home stops it");
        for sticky in ["/srv/sticky", "/srv/shared-sticky"] {
            let why = reach(sticky).unwrap();
            assert!(why.contains("sticky"), "{why}");
        }
        assert_eq!(reach("/srv/own-sticky"), None, "the builder owns it");
        for linked in [
            "/srv/abs/snapshots",
            "/srv/rel/snapshots",
            "/srv/hop/snapshots",
        ] {
            let why = reach(linked).unwrap();
            assert!(why.contains("search /home/seat "), "{linked}: {why}");
        }
        assert_eq!(
            reach("/srv/ok/snapshots"),
            None,
            "a link inside reachable dirs"
        );
        assert!(reach("/srv/loop/x").unwrap().contains("too many symlinks"));
        assert_eq!(reach("/srv/hgl/snapshots"), None, "the target itself");
        for through in [
            "/srv/via-file",
            "/srv/hgl/tool/../snapshots",
            "/srv/hgl/tool/x",
        ] {
            let why = reach(through).unwrap();
            assert!(
                why.contains("/srv/hgl/tool is not a directory"),
                "{through}: {why}"
            );
        }
        let root = Account {
            uid: 0,
            gids: vec![0],
        };
        assert_eq!(
            snapshot_dir_unreachable(Path::new("/home/seat/work/snapshots"), &root, |_| {
                unreachable!()
            }),
            None
        );
    }

    #[test]
    fn entries_keep_their_kind() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("tool");
        std::fs::write(&file, b"").unwrap();
        std::os::unix::fs::symlink("tool", d.path().join("link")).unwrap();
        assert!(matches!(Entry::of(d.path()), Ok(Entry::Dir(_))));
        assert_eq!(Entry::of(&file).unwrap(), Entry::Other);
        assert_eq!(
            Entry::of(&d.path().join("link")).unwrap(),
            Entry::Link("tool".into())
        );
    }

    #[test]
    fn snapshot_dir_is_absolute() {
        for (dir, valid) in [
            ("/srv/hgl-ai/snapshots", true),
            ("~/snapshots", false),
            ("snapshots", false),
            ("/srv/../home/x", false),
        ] {
            let b = Builder {
                snapshot_dir: Some(dir.into()),
                ..Builder::default()
            };
            assert_eq!(validate(&b, "host").is_ok(), valid, "{dir}");
        }
    }

    #[test]
    fn builder_user_allows_dotted_shortnames() {
        for (user, valid) in [
            ("build.role", true),
            (".", false),
            ("..", false),
            ("-x", false),
            ("a/b", false),
        ] {
            let b = Builder {
                user: Some(user.into()),
                ..Builder::default()
            };
            assert_eq!(validate(&b, "host").is_ok(), valid, "{user}");
        }
    }

    #[test]
    fn host_reserve_requires_a_pool_but_no_revision_list() {
        let mut b = Builder {
            step_reserve_gib: Some(12),
            ..Builder::default()
        };
        assert!(validate(&b, "host").is_err());
        b.step_memory_gib = Some(48);
        assert!(validate(&b, "host").is_ok());
    }

    #[test]
    fn step_growth_percent_is_a_percentage_of_a_pool() {
        let parse = |s: &str| toml::from_str::<Builder>(s).unwrap();
        assert_eq!(parse("step_memory_gib = 48").step_growth_percent, None);
        assert!(validate(&parse("step_growth_percent = 50"), "host").is_err());
        for (percent, valid) in [(0, true), (50, true), (100, true), (101, false)] {
            let b = parse(&format!(
                "step_memory_gib = 48\nstep_growth_percent = {percent}"
            ));
            assert_eq!(b.step_growth_percent, Some(percent));
            assert_eq!(validate(&b, "host").is_ok(), valid, "{percent}");
        }
    }

    #[test]
    fn a_figure_is_a_number_in_its_range_or_off() {
        let read = |s: &str| toml::from_str::<Builder>(&format!("step_memory_gib = 48\n{s}"));
        let off = read("step_small_mib = \"off\"").unwrap();
        assert_eq!(off.step_small_mib, Some(0));
        assert!(validate(&off, "host").is_ok());
        assert!(read("step_small_mib = \"none\"").is_err());
        assert!(read("step_small_mib = -1").is_err());
        // Valid before the figures had ranges, so still valid.
        let old = "step_backfill_seconds = 172800\nstep_peak_margin_percent = 1001";
        assert!(validate(&read(old).unwrap(), "host").is_ok());
        // A sampling time has no off.
        let poll = validate(&read("step_poll_ms = \"off\"").unwrap(), "host");
        assert_eq!(
            poll,
            Err("builder.step_poll_ms must be from 100 to 60000".into())
        );
    }

    #[test]
    fn parallel_revision_requires_a_native_budget() {
        let mut b = Builder::default();
        b.parallel_revisions.insert("demo".into(), 3);
        assert!(validate(&b, "host").is_err());
        b.step_memory_gib = Some(0);
        assert!(validate(&b, "host").is_err());
        b.step_memory_gib = Some(48);
        assert!(validate(&b, "host").is_ok());
        b.local = false;
        assert!(validate(&b, "host").is_err());
        b.local = true;
        b.parallel_revisions.insert("demo".into(), 0);
        assert!(validate(&b, "host").is_err());
    }

    #[test]
    fn remotes() {
        let b: Builder = toml::from_str(
            r#"
concurrency = 2
sdk = { hgraph = "~/sdk/hgraph" }
[[remote]]
platform = "windows"
ssh = "winbox"
work_dir = "C:/hgl-ai/work"
cargo_cache_gib = 7
"#,
        )
        .unwrap();
        validate(&b, "lab1").unwrap();
        assert_eq!(b.remote[0].shell, "powershell");
        assert_eq!(b.remote[0].label("lab1"), "lab1-windows");
        assert!(b.local);
        assert!(
            !b.worktree,
            "the existing in-process path stays the default"
        );
        assert!(!Builder::default().worktree);
        assert_eq!(b.cargo_cache_gib, 32);
        assert_eq!(b.cxx_cache_gib, 96);
        let disabled: Builder = toml::from_str("cxx_cache_gib = 0").unwrap();
        assert_eq!(disabled.cxx_cache_gib, 0);
        assert_eq!(b.remote[0].cargo_cache_gib, 7);
        let mut bad = b.clone();
        bad.remote[0].shell = "cmd".into();
        assert!(validate(&bad, "lab1").is_err());
        let mut bad = b.clone();
        bad.remote[0].label = Some("lab1".into());
        assert!(
            validate(&bad, "lab1").is_err(),
            "a remote's label is not the host's"
        );
        let mut bad = b.clone();
        bad.remote[0].ssh = "-oProxyCommand=x".into();
        assert!(validate(&bad, "lab1").is_err());
        assert!(validate(&b, &"h".repeat(20)).is_err(), "label too long");
        assert!(Builder::default().is_default());
    }
}
