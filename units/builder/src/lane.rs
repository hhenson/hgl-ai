//! The execution half of v2 service::Lane and execute_job. The caller owns
//! publication. A tree is taken through its command, never a second clone.
mod checkouts;
pub(crate) use checkouts::warms_task;
mod execute;
mod fixed;
mod prepare;
pub use fixed::MainPlatforms;
mod shell;
#[allow(unused_imports)]
use checkouts::*;
#[allow(unused_imports)]
pub(crate) use execute::LogLocation;
#[allow(unused_imports)]
use execute::*;
#[allow(unused_imports)]
use prepare::*;
#[allow(unused_imports)]
pub(crate) use prepare::{
    add_checks, cxx_active, generated_checks, largest_check, omitted, reserved_check,
};
mod checks;
pub(crate) mod compare;
pub(crate) mod compile;
mod faults;
mod files;
pub(crate) mod gates;
pub(crate) mod named;
pub(crate) mod pins;
mod placement;
pub(crate) mod programs;
pub(crate) mod ready;
mod releases;
mod reviewed;
#[cfg(test)]
pub(crate) mod scripted;
mod site;
mod stamp;
mod whole;
use crate::{
    Recipe,
    admit::{Identity, LaneFacts},
    build::{BuildStatus, Platform, SlotUse, Summary},
    driver::{self, Meta, Options},
    exec::{
        Cancel, CargoPaths, Executor, Workspace,
        local::Local,
        ssh::{Conn, Dialect, Ssh},
    },
    rank, request,
};
use anyhow::{Context, Result, bail, ensure};
pub use checks::Landed;
pub(crate) use faults::Met;
use gates::Outcome;
pub use reviewed::Reviewed;
pub(crate) use reviewed::WrongTarget;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
pub(crate) use site::CHECKS_EACH;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Gets the part of the preparation that begins, as the phase of the build's record.
pub(crate) type Told<'a> = &'a dyn Fn(&str);

/// Older Ready passes screened batch tips only at home. A non-full repository
/// plan already has a separate key and cannot answer a full unit train.
fn ready_can_answer_full_gate(b: &Value) -> bool {
    b["unit"] != crate::unit::REPOSITORY || b["full"] == true
}

#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) script: Option<Arc<scripted::Script>>,
    pub host: String,
    #[serde(default)]
    pub peers: BTreeMap<String, Peer>,
    pub root: PathBuf,
    pub tree: PathBuf,
    pub checks: PathBuf,
    pub toolchain: String,
    #[serde(default)]
    pub rust_default: Option<String>,
    pub source_cache_bytes: Option<u64>,
    pub cxx_history_rows: Option<std::num::NonZeroU16>,
    #[serde(default)]
    pub sdk: BTreeMap<String, String>,
    #[serde(default)]
    pub git_urls: BTreeMap<String, String>,
    /// Landed versions of `units/checks` that judge no build here, each by its commit or the
    /// first 12 digits of it: the way past one that cannot judge (hgl-ai#4453).
    #[serde(default)]
    pub checks_skip: Vec<String>,
    /// setting: rights: exact repository whose builds run generated checks and reviewed plans
    #[serde(default)]
    pub judge_repository: Option<String>,
    // Optional read-only Git object stores on the executor, by repository.
    #[serde(default)]
    pub placement_sources: BTreeMap<String, String>,
    /// setting: rights: repositories and platforms allowed for fixed main builds
    #[serde(default)]
    pub main_platforms: BTreeMap<String, MainPlatforms>,
    #[serde(default)]
    pub remote: Option<Remote>,
    #[serde(default)]
    pub resources: crate::config::Builder,
    // Its own reader refuses a bad `waits` table without the rest.
    #[serde(skip)]
    pub waits: crate::waits::Live,
}
impl Settings {
    /// Whether `repo` is the configured repository whose builds run generated
    /// checks, target verification and reviewed first-unit plans.
    pub(crate) fn is_judge(&self, repo: &str) -> bool {
        self.judge_repository.as_deref() == Some(repo)
    }

    /// The directory of the recipes that `recipe activate` installed for `repo`. A unit
    /// can have the same name in two repositories. `=` is in no unit's name.
    pub(crate) fn installed_recipes(&self, repo: &str) -> PathBuf {
        let placement = self.root.join("placement");
        if repo == crate::unit::HOME {
            placement
        } else {
            placement.join(format!("repo={repo}"))
        }
    }
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub platform: Platform,
    pub arch: String,
    #[serde(default)]
    pub sdks: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub slots: u32,
}
#[derive(Debug, Clone, Deserialize)]
pub struct Remote {
    pub alias: String,
    pub root: String,
    pub platform: Platform,
    pub arch: String,
    pub dialect: String,
    pub ssh: PathBuf,
    #[serde(default)]
    pub tree: Option<String>,
    #[serde(default)]
    pub checks: Option<String>,
    #[serde(default)]
    pub cap: Option<String>,
    #[serde(default)]
    pub lan: crate::config::lan::Lan,
}
struct Connection {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Lane {
    fn drop(&mut self) {
        if let Some(conn) = self.connection.get_mut().unwrap().take() {
            conn.stop.send_replace(true);
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct NotOnForge(String);

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct RemovalRefused(String);

/// What became of an opening that was to be removed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Removal {
    /// No place stands any more.
    Gone,
    /// Another opening has the place, so nothing is left of this one.
    Other,
    /// Tree was not asked: the opening may be another one of the same name.
    Void,
}

/// `HOST=REPO=ISSUE` of a place, which can be a copy for a purpose.
fn task_of(place: &str) -> String {
    let parts: Vec<_> = place.splitn(4, '=').take(3).collect();
    parts.join("=")
}

#[derive(Default)]
struct Fences {
    held: std::sync::Mutex<std::collections::BTreeSet<String>>,
    released: std::sync::Condvar,
}

pub(crate) struct Fence {
    fences: Arc<Fences>,
    task: String,
}

impl Drop for Fence {
    fn drop(&mut self) {
        let mut fenced = self.fences.held.lock().unwrap();
        fenced.remove(&self.task);
        self.fences.released.notify_all();
    }
}

struct ListedCheckout {
    key: String,
    dir: Result<String>,
    /// Normalized path even when the directory no longer exists on disk.
    path: Option<String>,
    user: Value,
}

pub struct Lane {
    pub cfg: Settings,
    pub exec: Arc<dyn Executor>,
    ssh: Option<Arc<Ssh>>,
    connection: std::sync::Mutex<Option<Connection>>,
    pub arch: String,
    workspaces: std::sync::Mutex<BTreeMap<String, Workspace>>,
    /// The builds that asked tree for a checkout and have not given it back. tree can
    /// give one that the build then has no workspace for.
    taking: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// What tree named in its answer to the last make or copy for a build, until its record
    /// has it.
    openings: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    /// The tasks for whose places tree works here now. See [`Lane::fence`].
    fences: Arc<Fences>,
    /// See [`Lane::free_at`].
    releases: releases::Releases,
    gates: gates::Gates,
    gate_targets: reviewed::Shared,
    /// Original owner to last reader, until the worker retires the owner's claim.
    /// The release can finish after its async waiter has expired.
    returned: std::sync::Mutex<BTreeMap<String, String>>,
    admission: Option<Arc<driver::admission::Host>>,
    // Set only after the execution site has answered its startup probes.
    pub(crate) site_processors: Option<usize>,
    pub(crate) serial_jobs: std::sync::RwLock<driver::figures::Rules>,
    /// At the last look a former command kept this host from making a new checkout.
    refuses: tokio::sync::watch::Sender<bool>,
    /// Held during a look, so that an older one does not have the last word.
    looking: std::sync::Mutex<()>,
    /// Set until the first look of a start is over: whether tree has given no list yet for a
    /// look at this. See [`Lane::await_first_look`].
    unproven: std::sync::Mutex<Option<bool>>,
    pub(crate) resource_limit: crate::exec::ArtifactLimit,
    pub(crate) artifact_limit: crate::exec::ArtifactLimit,
    pub(crate) artifacts_listed: crate::exec::ArtifactsListed,
    pub(crate) operating: crate::operating::Live,
}

pub fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().with_context(|| format!("missing {key}"))
}
fn not_free(e: crate::exec::HostError) -> anyhow::Error {
    anyhow::anyhow!("the checkout is not free: {}", e.into_reason())
}
fn clean(p: &Path) -> bool {
    !p.is_absolute()
        && p.components().all(|p| {
            matches!(
                p,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
}

pub fn digest(input: &[u8]) -> u64 {
    crate::digest(input)
}

/// A landed build has no task of its own. Borrow a detached task checkout
/// exactly as Ready does. Tree accepts 19 decimal digits, while forge issue
/// numbers are signed 64-bit. Reuse the lowest free number on each host.
pub(crate) const FIRST_POOL_TREE: u64 = 9_300_000_000_000_000_000;

/// The option of `tree list` that leaves out the sizes.
const NO_SIZE: &str = "--no-size";

pub(crate) fn pooled(r: &Value) -> bool {
    matches!(r["purpose"].as_str(), Some("artifact" | "release" | "main"))
}

pub(crate) fn task_issue(r: &Value) -> Option<u64> {
    let about = &r["asked"]["request"]["env"]["about"];
    if r["purpose"] == "gate" {
        about["issue"].as_u64().or_else(|| about["pr"].as_u64())
    } else if pooled(r) {
        None
    } else {
        about["issue"].as_u64().or_else(|| r["issue"].as_u64())
    }
    .filter(|&n| n > 0)
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct InvalidSteps(crate::recipe::RecipeError);

/// The build has no verdict. The summary has what is known of its steps, such as a failure
/// whose retry could not start.
#[derive(Debug, thiserror::Error)]
#[error("executor lost supervision")]
pub(crate) struct Unsupervised(pub Box<Summary>);

pub struct Prepared {
    pub main_plan: Option<Value>,
    pub(crate) main_tests: Option<String>,
    pub(crate) landed_resources: bool,
    /// Expected evidence from the full planner before compile-only filtering.
    pub gate_plan: Option<Value>,
    /// Compile-only plan, with the suites verified inside its archive, if any.
    pub compile_archived: Option<&'static [&'static str]>,
    pub checked_base: String,
    pub work_key: String,
    pub ready_key: Option<String>,
    pub ws: Workspace,
    pub meta: Meta,
    pub recipe: Recipe,
    pub opts: Options,
    pub checkout: String,
    pub tree: String,
    pub tree_key: String,
    pub identity: Identity,
    pub version: String,
    /// The commit compiled into its programs, for work that has one.
    pub stamp: Option<String>,
    /// What the record of an artifact has of its commit (`doc.builder.build.v2`).
    pub files: Option<BTreeMap<String, String>>,
    /// The commit and the time of its kit, for the record of an artifact that has one.
    pub kit: Option<Value>,
    pub packed: Value,
    /// The plan of both recipe files, for a gate or Ready build of a whole repository.
    pub whole: Option<whole::Whole>,
    /// The plan of a target without a recipe on main.
    pub reviewed: Option<Reviewed>,
    /// The resolved directory of the target (`units/<unit>`, `libs/<lib>`, `kit`, `contracts`, or `.`).
    pub(crate) dir: String,
}

/// Deploy knows a started service only by the version in its `up` (hgl-ai#3467).
pub(crate) fn stamped(repo: &str, purpose: &str) -> bool {
    repo == "hgl-ai" && purpose == "artifact"
}

impl Lane {
    pub async fn new(cfg: Settings) -> Result<Self> {
        Self::open(cfg, false).await
    }
    pub async fn for_shell(cfg: Settings) -> Result<Self> {
        Self::open(cfg, true).await
    }
    fn local(
        cfg: &Settings,
        shell: bool,
        admission: &mut Option<Arc<driver::admission::Host>>,
        operating: crate::operating::Live,
    ) -> Result<Arc<dyn Executor>> {
        #[cfg(test)]
        if let Some(script) = &cfg.script {
            if cfg.resources.concurrency > 0 {
                *admission = Some(driver::admission::Host::scripted(
                    &cfg.resources,
                    &cfg.root.join("ledger"),
                )?);
            }
            return Ok(script.clone());
        }
        let local = Local::new(cfg.root.clone(), cfg.sdk.clone(), Default::default())
            .cxx_cache_gib(8)
            .cache_limits(cfg.source_cache_bytes, cfg.cxx_history_rows)
            .with_operating(operating)
            .with_waits(cfg.waits.clone())
            .on_host(&cfg.host)
            .rust_default(cfg.rust_default.clone())
            .programs([cfg.checks.clone()])
            .require_seatbelt(cfg!(target_os = "macos"));
        let local = if shell {
            local.beside_service()
        } else {
            local.recorded()?
        };
        if cfg.resources.concurrency > 0 {
            let pool = driver::admission::Host::native(
                cfg!(target_os = "macos"),
                #[cfg(target_os = "macos")]
                crate::exec::record::Records::new(cfg.root.join("records")),
                &cfg.resources,
                &cfg.root.join("ledger"),
            )?;
            tracing::info!(host = %cfg.host, "steps: {}", pool.mode());
            *admission = Some(pool);
        }
        Ok(Arc::new(local))
    }
    async fn open(cfg: Settings, shell: bool) -> Result<Self> {
        let mut ssh = None;
        let mut connection = None;
        ensure!(
            cfg.root.is_absolute() && !cfg.toolchain.is_empty(),
            "builder needs an absolute root and a toolchain fingerprint"
        );
        ensure!(
            regex::Regex::new("^[a-z0-9][a-z0-9-]{0,23}$")?.is_match(&cfg.host),
            "bad host"
        );
        for (host, peer) in &cfg.peers {
            ensure!(
                host != &cfg.host
                    && hgl_ai_kit::hub::is_host(host)
                    && host.len() <= 24
                    && crate::recipe::arch_ok(&peer.arch),
                "invalid builder peer"
            );
        }
        ensure!(
            cfg.checks_skip.iter().all(|v| (12..=40).contains(&v.len())
                && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))),
            "checks_skip takes commits, each with 12 to 40 lowercase hex digits"
        );
        ensure!(
            cfg.judge_repository
                .as_deref()
                .is_none_or(hgl_ai_kit::hub::is_repo),
            "invalid judge_repository"
        );
        fs::create_dir_all(&cfg.root)?;
        let mut arch = std::env::consts::ARCH.to_owned();
        let mut admission = None;
        let operating = crate::operating::Live::default();
        let artifacts = driver::figures::artifacts(&cfg.resources).map_err(anyhow::Error::msg)?;
        let artifacts_listed =
            driver::figures::artifacts_listed(&cfg.resources).map_err(anyhow::Error::msg)?;
        let exec: Arc<dyn Executor> = if let Some(remote) = &cfg.remote {
            let dialect = Dialect::parse(&remote.dialect).context("unknown remote shell")?;
            ensure!(
                remote.platform != Platform::Macos,
                "a macOS builder must run locally"
            );
            ensure!(
                crate::recipe::arch_ok(&remote.arch),
                "invalid remote architecture"
            );
            ensure!(
                [&remote.tree, &remote.checks, &remote.cap]
                    .into_iter()
                    .all(|p| p.as_ref().is_some_and(|p| !p.is_empty())),
                "remote tree, checks and cap paths are required"
            );
            let connect = if shell { Conn::borrowed } else { Conn::new };
            let conn = connect(
                &cfg.host,
                &remote.alias,
                remote.ssh.clone(),
                &cfg.root,
                dialect,
            )?;
            remote.lan.validate().map_err(anyhow::Error::msg)?;
            let router = Arc::new(
                crate::exec::route::Router::new(remote.lan.clone(), remote.ssh.clone())
                    .with_operating(operating.clone()),
            );
            conn.route_via(router.clone());
            arch = remote.arch.clone();
            let lane = Ssh::new(
                remote.platform,
                dialect,
                &remote.root,
                cfg.sdk.clone(),
                conn.clone(),
            )
            .with_cap(remote.cap.as_deref().context("missing remote cap")?)
            .with_waits(cfg.waits.clone())
            .with_journal(cfg.root.join("remote-commands"))
            .with_checks(remote.checks.as_deref().context("missing remote checks")?);
            let lane = if shell {
                router.connect(&conn).await.map_err(anyhow::Error::msg)?;
                let lane = tokio::task::spawn_blocking(move || lane.following()).await?;
                Arc::new(lane.map_err(|e| anyhow::anyhow!("{e:?}"))?)
            } else {
                let lane = Arc::new(lane.recorded());
                let (stop, rx) = tokio::sync::watch::channel(false);
                let task = tokio::spawn(crate::exec::ssh::supervise(
                    conn,
                    std::time::Duration::from_secs(30),
                    lane.kick(),
                    rx,
                ));
                connection = Some(Connection { stop, task });
                lane
            };
            ssh = Some(lane.clone());
            lane
        } else {
            Self::local(&cfg, shell, &mut admission, operating.clone())?
        };
        let mut lane = Self {
            workspaces: Default::default(),
            taking: Default::default(),
            openings: Default::default(),
            fences: Default::default(),
            releases: Default::default(),
            gates: Default::default(),
            gate_targets: Default::default(),
            returned: Default::default(),
            ssh,
            connection: std::sync::Mutex::new(connection),
            site_processors: None,
            serial_jobs: std::sync::RwLock::new(driver::figures::Rules::unpooled(&cfg.resources)),
            resource_limit: crate::exec::ArtifactLimit::of(driver::figures::resource_store(
                &cfg.resources,
            )),
            cfg,
            exec,
            arch,
            admission,
            operating,
            refuses: Default::default(),
            looking: Default::default(),
            unproven: Default::default(),
            artifact_limit: crate::exec::ArtifactLimit::of(artifacts),
            artifacts_listed: crate::exec::ArtifactsListed::of(artifacts_listed),
        };
        lane.check_site().await?;
        Ok(lane)
    }
    pub async fn disconnect(&self) {
        let conn = self.connection.lock().unwrap().take();
        if let Some(conn) = conn {
            conn.stop.send_replace(true);
            let _ = conn.task.await;
        }
    }
    /// A shell can outlast the builder that owned the remote at its start.
    pub(crate) fn follow_owner(&self) -> Result<()> {
        let Some(ssh) = &self.ssh else {
            return Ok(());
        };
        ssh.follow_owner().map_err(|e| anyhow::anyhow!("{e:?}"))
    }
    /// The step pool, on a native lane that has one.
    pub(crate) fn pool(&self) -> Option<&Arc<driver::admission::Host>> {
        self.admission.as_ref()
    }
    pub fn platform(&self) -> String {
        format!(
            "{}-{}",
            self.exec.platform(),
            if self.arch == "aarch64" {
                "arm64"
            } else {
                &self.arch
            }
        )
    }

    pub(crate) fn git(&self, src: &str, args: &[&str]) -> Result<String> {
        let out = self
            .exec
            .git(src, args)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(out.ok, "cannot verify checkout ({})", args[0]);
        Ok(out.stdout.trim_end().into())
    }
    pub(crate) fn fetch_main(&self, src: &str, repo: &str, cancel: &Cancel) -> Result<()> {
        ensure!(hgl_ai_kit::hub::is_repo(repo), "invalid repository");
        // A task, main and recipe activation all update the same ref. Include
        // shell processes and proxied builds without locking unrelated repos.
        let lock = self
            .cfg
            .root
            .join("tree-fetch")
            .join(format!("{repo}.lock"));
        let fetched = crate::exec::ResourceWait::unbounded("the fetch of main", cancel)
            .lock(&lock)
            .map_err(anyhow::Error::msg)
            .and_then(|_held| {
                self.exec
                    .fetch_main(src, repo, cancel)
                    .map_err(|e| anyhow::anyhow!("fetching main: {e:?}"))
            });
        ensure!(!cancel.is_cancelled(), "ended");
        fetched
    }

    /// This lane as the proxy of an executor that is not connected.
    #[cfg(test)]
    pub(crate) fn cut_off(self) -> Self {
        let root = &self.cfg.root;
        let conn = Conn::direct("cut-off", "cut-off", "ssh".into(), root, Dialect::Posix);
        self.proxy_of(Arc::new(Ssh::new(
            Platform::Linux,
            Dialect::Posix,
            "/unused",
            Default::default(),
            conn.unwrap(),
        )))
    }

    #[cfg(test)]
    pub(crate) fn proxy_of(mut self, ssh: Arc<Ssh>) -> Self {
        self.ssh = Some(ssh);
        self
    }

    pub(crate) fn version(&self, src: &str, dir: &str) -> Result<String> {
        self.version_at(src, dir, "HEAD")
    }

    pub(crate) fn version_at(&self, src: &str, dir: &str, rev: &str) -> Result<String> {
        crate::history::version_at(dir, rev, |args| self.git(src, args))
    }
}

/// `YYYYMMDDTHHMMSSZ-` and 1 to 143 letters, digits, `_` or `-`.
fn is_turn_id(id: &str) -> bool {
    let b = id.as_bytes();
    (18..=160).contains(&b.len())
        && b.iter().enumerate().all(|(i, c)| match i {
            8 => *c == b'T',
            15 => *c == b'Z',
            16 => *c == b'-',
            0..=14 => c.is_ascii_digit(),
            _ => c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'),
        })
}

#[cfg(test)]
mod tests {
    use super::{cxx_active, other_user};
    use serde_json::{Value, json};

    #[test]
    fn only_a_valid_other_holder_proves_that_a_build_has_no_tree() {
        const OWNER: &str = "20261219-090500-ab12cd";
        const OTHER: &str = "20261219-085000-4c2a19";
        const TURN: &str = "20261219T090000Z-host-a-impl-demo-12-1-1";
        let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        for holder in [
            json!({"kind":"build","build":OTHER}),
            json!({"kind":"run","run":OTHER}),
            json!({"kind":"turn","seat":seat,"turn":TURN}),
        ] {
            assert!(other_user(&holder, OWNER), "{holder}");
        }
        for holder in [
            Value::Null,
            json!("build"),
            json!({}),
            json!({"kind":"build"}),
            json!({"kind":"build","build":OWNER}),
            json!({"kind":"build","build":"x"}),
            json!({"kind":"build","build":OTHER,"run":OTHER}),
            json!({"kind":"build","build":OTHER,"run":null}),
            json!({"kind":"run","build":OTHER}),
            json!({"kind":"turn","turn":TURN}),
            json!({"kind":"turn","seat":{"kind":"worker"},"turn":TURN}),
            json!({"kind":"turn","seat":seat,"turn":OTHER}),
            json!({"kind":"turn","seat":seat,"turn":"20261219T090000Z-"}),
            json!({"kind":"person","build":OTHER}),
        ] {
            assert!(!other_user(&holder, OWNER), "{holder}");
        }
    }

    #[test]
    fn only_unmodified_active_recipe_builds_can_publish_cxx_candidates() {
        let omitted = Some("runtime-plain");
        let one = [String::from("runtime-plain")];
        let subset = Some(&one[..]);
        for p in ["artifact", "release", "gate", "ready"] {
            assert!(cxx_active(p, false, true, None, None), "{p}");
            assert!(!cxx_active(p, true, true, None, None), "{p}");
            assert!(!cxx_active(p, false, false, None, None), "{p}");
            assert!(!cxx_active(p, false, true, omitted, None), "{p}");
            assert!(!cxx_active(p, false, true, None, subset), "{p}");
        }
        for p in ["iterate", "custom"] {
            assert!(!cxx_active(p, false, true, None, None), "{p}");
        }
    }
}
