//! The execution half of v2 service::Lane and execute_job. The caller owns
//! publication. A tree is taken through its command, never a second clone.
mod checks;
pub(crate) mod compare;
pub(crate) mod compile;
mod faults;
mod files;
pub(crate) mod gates;
pub(crate) mod pins;
mod placement;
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
    request,
    turn::Turn,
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
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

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
    #[serde(default)]
    pub sdk: BTreeMap<String, String>,
    #[serde(default)]
    pub git_urls: BTreeMap<String, String>,
    /// Landed versions of `units/checks` that judge no build here, each by its commit or the
    /// first 12 digits of it: the way past one that cannot judge (hgl-ai#4453).
    #[serde(default)]
    pub checks_skip: Vec<String>,
    // Optional read-only Git object stores on the executor, by repository.
    #[serde(default)]
    pub placement_sources: BTreeMap<String, String>,
    #[serde(default)]
    pub remote: Option<Remote>,
    #[serde(default)]
    pub resources: crate::config::Builder,
    // Its own reader refuses a bad `waits` table without the rest.
    #[serde(skip)]
    pub waits: crate::waits::Live,
}
impl Settings {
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
    pub(crate) artifact_limit: crate::exec::ArtifactLimit,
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
pub(crate) fn generated_checks(purpose: &str) -> impl Iterator<Item = &'static str> {
    let main = matches!(purpose, "artifact" | "release");
    ["change", "contracts", "units", "literals"]
        .into_iter()
        .filter(move |check| !main || *check != "change")
}

/// A built-in check as a step. It has no limit of its own, so it asks for the default.
fn check_step(check: &str, run: &str) -> Result<crate::recipe::Step> {
    let step = json!({"name":format!("checks-{check}"),"run":run});
    Ok(serde_json::from_value(step)?)
}

/// The built-in check that asks for the most memory, and the bytes.
pub(crate) fn largest_check() -> (String, u64) {
    let checks = generated_checks("change").map(|check| {
        let step = check_step(check, "").expect("a built-in check is a step");
        (step.memcap_bytes(), step.name)
    });
    let (bytes, name) = checks.max().expect("there are built-in checks");
    (name, bytes)
}

pub(crate) fn reserved_check(step: &crate::recipe::Step) -> bool {
    step.name.starts_with("checks-")
}

pub(crate) fn add_checks(recipe: &mut Recipe, purpose: &str, main: &str) -> Result<()> {
    let mut steps = Vec::new();
    for check in generated_checks(purpose) {
        let base = if matches!(check, "change" | "contracts") {
            format!(" --base {main}")
        } else {
            String::new()
        };
        let run = format!("\"${}\" {check}{base}", driver::known::CHECKS_ENV);
        steps.push(check_step(check, &run)?);
    }
    ensure!(
        !recipe.steps.iter().any(reserved_check),
        "reserved check name"
    );
    steps.append(&mut recipe.steps);
    recipe.steps = steps;
    Ok(())
}

// The caller has intersected the decisions on main and in the candidate.
pub(crate) fn omitted(
    decisions: &[Value],
    step: &crate::recipe::Step,
    platform: Platform,
    arch: Option<&str>,
) -> bool {
    decisions.iter().any(|o| {
        (o["platform"].is_null() || o["platform"] == platform.as_str())
            && (o["arch"].is_null() || o["arch"].as_str() == arch)
            && match o["what"].as_str() {
                Some("target") => step.target.as_deref().is_some_and(|v| o["target"] == v),
                Some("package") => step.package.as_deref().is_some_and(|v| o["package"] == v),
                _ => false,
            }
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
    matches!(r["purpose"].as_str(), Some("artifact" | "release"))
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
    pub packed: Value,
    /// The plan of both recipe files, for a gate or Ready build of a whole repository.
    pub whole: Option<whole::Whole>,
    /// The plan of a target without a recipe on main.
    pub reviewed: Option<Reviewed>,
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
        fs::create_dir_all(&cfg.root)?;
        let mut arch = std::env::consts::ARCH.to_owned();
        let mut admission = None;
        let artifacts = driver::figures::artifacts(&cfg.resources).map_err(anyhow::Error::msg)?;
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
            let router = Arc::new(crate::exec::route::Router::new(
                remote.lan.clone(),
                remote.ssh.clone(),
            ));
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
            Self::local(&cfg, shell, &mut admission)?
        };
        let mut lane = Self {
            workspaces: Default::default(),
            taking: Default::default(),
            openings: Default::default(),
            fences: Default::default(),
            releases: Default::default(),
            gates: Default::default(),
            returned: Default::default(),
            ssh,
            connection: std::sync::Mutex::new(connection),
            site_processors: None,
            serial_jobs: std::sync::RwLock::new(driver::figures::Rules::unpooled(&cfg.resources)),
            cfg,
            exec,
            arch,
            admission,
            refuses: Default::default(),
            looking: Default::default(),
            unproven: Default::default(),
            artifact_limit: crate::exec::ArtifactLimit::of(artifacts),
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
    pub fn shell_marker(&self, user: &str) -> Result<PathBuf> {
        crate::build::check_build_id(user)?;
        Ok(self.cfg.root.join("shell-users").join(user))
    }
    /// Hold the marker of `user` while its process lives. It is on the disk before tree is
    /// asked for a checkout: with neither a marker nor a build nobody would free that one.
    pub fn hold_shell_marker(&self, user: &str) -> Result<(PathBuf, crate::lock::FileLock)> {
        let marker = self.shell_marker(user)?;
        let dir = marker.parent().context("invalid shell marker")?;
        crate::durable::make_dir(dir)?;
        let held = crate::lock::FileLock::lock_file(&marker)?;
        fs::File::open(&marker)?.sync_all()?;
        crate::durable::sync(dir)?;
        Ok((marker, held))
    }
    /// The step pool, on a native lane that has one.
    pub(crate) fn pool(&self) -> Option<&Arc<driver::admission::Host>> {
        self.admission.as_ref()
    }
    /// Free the checkouts whose user is no build and has ended: a shell, or a recipe
    /// activation whose command would not end. With `main`, only the main checkout of that
    /// repository: a build that needs it waits for no other.
    pub fn reclaim_shells(&self, main: Option<&str>) -> Result<()> {
        let dir = self.cfg.root.join("shell-users");
        if !dir.exists() {
            return Ok(());
        }
        let mut users = Vec::new();
        for item in fs::read_dir(dir)? {
            let user = item?
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("bad shell user"))?;
            users.push(user);
        }
        if let Some(repo) = main
            && !users.is_empty()
        {
            let key = format!("{}={repo}", self.cfg.host);
            let rows = self.listed()?;
            let rows = rows.as_array().context("invalid tree list")?;
            users.retain(|user| {
                rows.iter().any(|row| {
                    row["host"] == self.cfg.host
                        && row["key"] == key
                        && row["user"]["kind"] == "build"
                        && row["user"]["build"] == *user
                })
            });
        }
        let mut result = Ok(());
        for user in users {
            let reclaim = || -> Result<()> {
                let path = self.shell_marker(&user)?;
                // Another sweep can have removed the file, and its user made it again.
                if let Some(held) = crate::lock::FileLock::try_lock_existing(&path)?
                    && held.is_at(&path)
                    && self.free_owned(&user)?
                {
                    fs::remove_file(path)?;
                }
                Ok(())
            };
            result = result.and(reclaim());
        }
        result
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
    pub fn tree(&self, cmd: &str, args: &[&str], input: Option<Value>) -> Result<Value> {
        let (exit, result) = self.tree_command(cmd, args, input)?;
        if exit == Some(1) && result["code"] == "merge-conflict" {
            return Err(ready::Refused(format!("tree {cmd}: {}", field(&result, "error")?)).into());
        }
        if exit == Some(1) && cmd == "remove" {
            return Err(RemovalRefused(field(&result, "error")?.into()).into());
        }
        ensure!(exit == Some(0), "tree {cmd}: {}", field(&result, "error")?);
        Ok(result)
    }
    /// Tree's list, without the sizes: their walk of every checkout takes minutes on a host
    /// with many, and nothing here reads them (hgl-ai#6569).
    pub(crate) fn listed(&self) -> Result<Value> {
        self.tree("list", &[NO_SIZE], None)
    }
    /// Keep every other make, copy and removal of this process off the task of `place` until
    /// this goes. Those of other tasks go on.
    pub(crate) fn fence(&self, place: &str) -> Fence {
        let task = task_of(place);
        let mut fenced = self.fences.held.lock().unwrap();
        while !fenced.insert(task.clone()) {
            fenced = self.fences.released.wait(fenced).unwrap();
        }
        Fence {
            fences: self.fences.clone(),
            task,
        }
    }

    /// Whether [`Self::fence`] would wait.
    #[cfg(test)]
    pub(crate) fn is_fenced(&self, place: &str) -> bool {
        self.fences.held.lock().unwrap().contains(&task_of(place))
    }

    /// Remove `place` in the opening `opening`, at the end known by `id`. Tree judges both
    /// under its lock, so this can run again at any time. `holds` tells whether the opening
    /// still means what it did: it is asked after every wait, and no build here is given the
    /// place between its answer and tree's.
    pub(crate) fn remove_opening(
        &self,
        place: &str,
        opening: &str,
        id: &str,
        holds: impl FnOnce() -> Result<bool>,
    ) -> Result<Removal> {
        self.settle_place(place)?;
        let _fence = self.fence(place);
        if !holds()? {
            return Ok(Removal::Void);
        }
        let args = [place, "--opening", opening, "--id", id];
        let (exit, result) = self.tree_command("remove", &args, None)?;
        let code = result["code"].as_str().filter(|_| exit == Some(1));
        match (exit, code) {
            // Another service can have removed it already.
            (Some(0), _) | (_, Some("gone")) => Ok(Removal::Gone),
            (_, Some("other-opening")) => {
                tracing::info!(%place, %opening, "another opening has the place");
                Ok(Removal::Other)
            }
            (_, Some("not-on-forge")) => Err(NotOnForge(field(&result, "error")?.into()).into()),
            _ => bail!("{}", field(&result, "error")?),
        }
    }
    /// The opening of its task's place that the build `id` was given here, once.
    pub(crate) fn opening_of(&self, id: &str) -> Option<String> {
        self.openings.lock().unwrap().remove(id)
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
    /// Give the tree back. Retry while a writer or another reader still needs it.
    pub fn free(&self, key: &str, id: &str) -> Result<bool> {
        Ok(self.release(key, id)? == Outcome::Freed)
    }

    pub(crate) fn release(&self, key: &str, id: &str) -> Result<Outcome> {
        self.free_at(key, id, None, || ())
    }

    /// [`Lane::free`], which calls `waits` once it finds another release of `key` under way
    /// (tests).
    #[doc(hidden)]
    pub fn free_told(&self, key: &str, id: &str, waits: impl FnOnce()) -> Result<bool> {
        Ok(self.free_at(key, id, None, waits)? == Outcome::Freed)
    }

    // Called under the release lock. On either side of cleanup and before
    // joining, a failed proof invalidates every outstanding reader grant.
    fn settled_for_use(&self, key: &str, id: &str, dir: Option<&str>) -> bool {
        self.exec.settle(dir).inspect_err(|error| {
            self.gates.withdraw(key);
            tracing::warn!(%id, %key, ?error, "keeping a checkout that a command may still write");
        }).is_ok()
    }

    // Without a workspace the build failed while it took the tree, or before a restart.
    // If `dir` is not known either, a command in any checkout counts.
    fn free_at(
        &self,
        key: &str,
        id: &str,
        dir: Option<String>,
        waits: impl FnOnce(),
    ) -> Result<Outcome> {
        // One at a time from the cleanup to the release. Else a second call for the same
        // build could still clean when the next build has the checkout.
        let turn = self.releases.turn(key);
        let _one = turn.wait(waits);
        // A sweep of the owner can have queued behind its last reader.
        if self.returned.lock().unwrap().contains_key(id) {
            return Ok(Outcome::Freed);
        }
        // Only tree's user can return a shared checkout, once the last reader leaves.
        if self.lent(id) {
            return Ok(Outcome::Lent);
        }
        let workspace = self.workspaces.lock().unwrap().get(id).cloned();
        let dir = workspace.as_ref().and_then(|ws| ws.job.clone()).or(dir);
        let settled = || self.settled_for_use(key, id, dir.as_deref());
        if !settled() {
            return Ok(Outcome::Kept);
        }
        let cleanup = workspace
            .as_ref()
            .map(|ws| self.exec.cleanup(ws))
            .transpose();
        // The cleanup's own commands count too.
        if !settled() {
            return Ok(Outcome::Kept);
        }
        if workspace
            .as_ref()
            .is_some_and(|ws| Path::new(&ws.build).starts_with(&ws.tmp))
        {
            cleanup
                .as_ref()
                .map_err(|e| anyhow::anyhow!("cleaning gate reader: {e:?}"))?;
            self.forget_reader(id)?;
        }
        self.workspaces.lock().unwrap().remove(id);
        let owner = match self.gates.leave(key, id) {
            gates::Release::Done(freed) => {
                if freed == Outcome::Freed {
                    self.taking.lock().unwrap().remove(id);
                }
                cleanup.map_err(|e| anyhow::anyhow!("cleaning workspace: {e:?}"))?;
                return Ok(freed);
            }
            gates::Release::Last(owner) => owner,
        };
        if self.has_readers(key)? {
            return Ok(Outcome::Lent);
        }
        let (exit, result) = self.tree_command(
            "free",
            &[],
            Some(json!({"key":key,"user":{"kind":"build","build":owner}})),
        )?;
        // On replay another user may have taken the tree already.
        // Our build owes no further release in that case.
        if exit == Some(1) && result["code"] == "in-use" {
            // Without that user named, such as while another command has the place's lock,
            // our claim can still stand.
            if !other_user(&result["holder"], &owner) {
                tracing::warn!(%id, %key, "tree names no other user: the release stays pending");
                cleanup.map_err(|e| anyhow::anyhow!("cleaning workspace: {e:?}"))?;
                return Ok(Outcome::Kept);
            }
        } else {
            if exit != Some(0) {
                bail!("{}", field(&result, "error")?);
            }
            ensure!(
                result["key"] == key && result["freed"].is_boolean(),
                "invalid tree free result"
            );
        }
        self.gates.released(key, &owner);
        if owner != id {
            self.returned
                .lock()
                .unwrap()
                .insert(owner.clone(), id.into());
        }
        self.taking.lock().unwrap().remove(&owner);
        cleanup.map_err(|e| anyhow::anyhow!("cleaning workspace: {e:?}"))?;
        self.taking.lock().unwrap().remove(id);
        Ok(Outcome::Freed)
    }

    /// Whether build `id` asked for a checkout here and may still have it.
    pub(crate) fn holds(&self, id: &str) -> bool {
        self.taking.lock().unwrap().contains(id)
    }

    /// The builds that have a checkout on this host, by tree's own list.
    pub(crate) fn build_users(&self) -> Result<std::collections::BTreeSet<String>> {
        let rows = self.listed()?;
        let users = rows.as_array().context("invalid tree list")?.iter();
        Ok(users
            .filter(|row| row["host"] == self.cfg.host && row["user"]["kind"] == "build")
            .filter_map(|row| row["user"]["build"].as_str())
            .filter(|id| crate::build::check_build_id(id).is_ok())
            .map(str::to_owned)
            .collect())
    }

    // Recovery also covers a lost make/copy reply. Never give back a
    // different user's tree (including a later user of this same key).
    pub fn free_owned(&self, id: &str) -> Result<bool> {
        Ok(self.release_owned(id)? == Outcome::Freed)
    }

    pub(crate) fn release_owned(&self, id: &str) -> Result<Outcome> {
        if self.returned.lock().unwrap().contains_key(id) {
            return Ok(Outcome::Freed);
        }
        // Tree only lists the first build. A reader can also fail during preparation.
        if let Some(key) = self.gates.key(id) {
            return self.release(&key, id);
        }
        // A make or copy whose reply was lost may write its row after this list.
        if let Err(error) = self.exec.settle_tree() {
            tracing::warn!(%id, ?error, "a lost command of tree may still take a checkout");
            return Ok(Outcome::Kept);
        }
        let rows = self.listed()?;
        let rows = rows.as_array().context("invalid tree list")?;
        let mut outcome = self.recover_reader(id, rows)?;
        for row in rows {
            if row["host"] == self.cfg.host
                && row["user"]["kind"] == "build"
                && row["user"]["build"] == id
            {
                let dir = self.checkout_dir(&json!({"dir":row["path"]})).ok();
                let result = self.free_at(field(row, "key")?, id, dir, || ())?;
                if result != Outcome::Freed {
                    outcome = result;
                }
            }
        }
        if outcome == Outcome::Freed {
            self.taking.lock().unwrap().remove(id);
        }
        Ok(outcome)
    }

    /// Settle any former writer before asking tree to move checkout `key`.
    fn before_change(&self, key: &str, borrower: Option<&Value>) -> Result<bool> {
        if self.exec.unsettled() {
            let mut others = Vec::new();
            let mut listed = false;
            for row in self.checkouts()? {
                if row.key == key {
                    // A kept writer on another user's claimed checkout
                    // cannot prevent a borrower from trying the next one.
                    if !row.user.is_null() && borrower.is_some_and(|user| *user != row.user) {
                        return Ok(false);
                    }
                    self.settle(&row.dir?)?;
                    listed = true;
                } else if let Ok(dir) = row.dir {
                    others.push(dir);
                }
            }
            if !listed {
                self.settle_new(others)?;
            }
        }
        Ok(true)
    }

    fn change_tree(&self, cmd: &str, key: &str, request: Value) -> Result<Value> {
        self.before_change(key, None)?;
        let _fence = self.fence(key);
        self.tree(cmd, &[], Some(request))
    }

    fn take_pooled(
        &self,
        repo: &str,
        head: &str,
        user: &Value,
        cancel: &Cancel,
    ) -> Result<(String, Value)> {
        // Tree arbitrates even across builder handover. Only a definite refusal
        // of this place lets us try another checkout. On a lost reply recovery must
        // find and free this user's claim before any further make.
        for issue in FIRST_POOL_TREE..=9_999_999_999_999_999_999 {
            ensure!(!cancel.is_cancelled(), "ended");
            let key = format!("{}={repo}={issue}", self.cfg.host);
            if !self.before_change(&key, Some(user))? {
                continue;
            }
            let request = json!({"task":{"repo":repo,"issue":issue},"user":user,"at":head});
            let (exit, result) = self.tree_command("make", &[], Some(request))?;
            if exit == Some(1) && matches!(result["code"].as_str(), Some("in-use" | "removed")) {
                continue;
            }
            ensure!(exit == Some(0), "tree make: {}", field(&result, "error")?);
            return Ok((key, result));
        }
        bail!("no free artifact checkout")
    }

    /// Before tree makes a new checkout, beside the listed ones `others`. Only tree knows
    /// where it goes: to none of these, and to no directory of this service (README). A
    /// command that may write anywhere else may write there.
    fn settle_new(&self, mut others: Vec<String>) -> Result<()> {
        // The records name what is below the root as it is configured, which can be
        // through a link.
        let service = [self.cfg.root.canonicalize()?, self.cfg.root.clone()];
        let inside = |dir: &String| service.iter().any(|s| Path::new(dir).starts_with(s));
        if self.ssh.is_none() && !others.iter().any(inside) {
            for root in &service {
                others.push(root.to_str().context("invalid root")?.into());
            }
        }
        self.exec.settle_outside(&others).map_err(not_free)
    }

    /// Look whether a former command keeps this host from making a new checkout. A remote
    /// executor ends its commands itself. Where tree gives no list, nothing shows that none does.
    pub(crate) fn look_new(&self) {
        let _one = self.looking.lock().unwrap_or_else(|e| e.into_inner());
        let mut listed = true;
        let mut keeps = || match self.checkouts() {
            Ok(rows) => {
                let dirs = rows.into_iter().filter_map(|row| row.dir.ok());
                self.settle_new(dirs.collect()).is_err()
            }
            Err(_) => {
                listed = false;
                true
            }
        };
        let mut refuses = self.ssh.is_none() && self.exec.unsettled() && keeps();
        let mut unproven = self.unproven.lock().unwrap();
        if let Some(unproven) = &mut *unproven {
            *unproven = !listed;
            refuses &= listed;
        }
        self.set_refuses(refuses);
    }

    fn set_refuses(&self, refuses: bool) {
        self.refuses
            .send_if_modified(|was| std::mem::replace(was, refuses) != refuses);
    }

    /// Until [`Self::first_look_over`] a list that is not there yet refuses no checkout: the
    /// builds of this host wait for it anyway.
    pub(crate) fn await_first_look(&self) {
        *self.unproven.lock().unwrap() = Some(true);
    }

    /// Builds start from now on. A former command that no look has cleared refuses them.
    pub(crate) fn first_look_over(&self) {
        let mut unproven = self.unproven.lock().unwrap();
        if unproven.take() == Some(true) && self.ssh.is_none() && self.exec.unsettled() {
            self.set_refuses(true);
        }
    }

    /// Whether it did at the last look, and may still.
    pub(crate) fn refuses(&self) -> bool {
        *self.refuses.borrow() && self.exec.unsettled()
    }

    /// Its `changed` returns when a look found otherwise than the one before.
    pub(crate) fn refusal_changes(&self) -> tokio::sync::watch::Receiver<bool> {
        self.refuses.subscribe()
    }

    /// As after a look that found that no new checkout can be made.
    #[cfg(test)]
    pub(crate) fn refuse_new(&self) {
        self.refuses.send_replace(true);
    }

    /// This lane as the proxy of an executor that is not connected.
    #[cfg(test)]
    pub(crate) fn cut_off(mut self) -> Self {
        let root = &self.cfg.root;
        let conn = Conn::direct("cut-off", "cut-off", "ssh".into(), root, Dialect::Posix);
        self.ssh = Some(Arc::new(Ssh::new(
            Platform::Linux,
            Dialect::Posix,
            "/unused",
            Default::default(),
            conn.unwrap(),
        )));
        self
    }

    /// The key and directory of each checkout that tree lists for this host.
    fn checkouts(&self) -> Result<Vec<ListedCheckout>> {
        let rows = self.listed()?;
        let mut found = Vec::new();
        for row in rows.as_array().context("invalid tree list")? {
            if row["host"] == self.cfg.host {
                let dir = self.checkout_dir(&json!({"dir":row["path"]}));
                found.push(ListedCheckout {
                    key: field(row, "key")?.to_owned(),
                    dir,
                    user: row["user"].clone(),
                });
            }
        }
        Ok(found)
    }

    /// Before tree removes the checkouts of `place`.
    pub(crate) fn settle_place(&self, place: &str) -> Result<()> {
        if self.exec.unsettled() {
            for ListedCheckout { key, dir, .. } in self.checkouts()? {
                if key
                    .strip_prefix(place)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
                {
                    self.settle(&dir?)?;
                }
            }
        }
        Ok(())
    }

    fn settle(&self, dir: &str) -> Result<()> {
        self.exec.settle(Some(dir)).map_err(not_free)
    }

    pub fn take(&self, record: &Value, cancel: &Cancel) -> Result<(Workspace, String)> {
        let (ws, key, _, _) = self.take_slot(record, cancel)?;
        Ok((ws, key))
    }

    fn take_slot(
        &self,
        record: &Value,
        cancel: &Cancel,
    ) -> Result<(Workspace, String, SlotUse, Option<String>)> {
        let id = field(record, "id")?;
        let repo = field(record, "repo")?;
        let head = field(record, "head").context("a pushed head is required")?;
        let user = json!({"kind":"build","build":id});
        let purpose = field(record, "purpose")?;
        let main = pooled(record);
        let mut expected = format!("{}={repo}", self.cfg.host);
        let mut base_sha = None;
        self.taking.lock().unwrap().insert(id.into());
        let result = if main {
            let (key, checkout) = self.take_pooled(repo, head, &user, cancel)?;
            expected = key;
            checkout
        } else {
            let issue = task_issue(record).context("no task")?;
            expected.push_str(&format!("={issue}"));
            let task = json!({"repo":repo,"issue":issue});
            // Tree makes a removed place again only for a later life of the task.
            let life = &request::asked_body(&record["asked"])["life"];
            let of_life = |mut request: Value| {
                if !life.is_null() {
                    request["life"] = life.clone();
                }
                request
            };
            if let Some(key) = request::asked_body(&record["asked"])["tree"].as_str() {
                let purpose = key
                    .strip_prefix(&format!("{expected}="))
                    .context("wrong task tree")?;
                ensure!(matches!(purpose, "test" | "debug"), "invalid role tree");
                expected = key.to_owned();
                self.change_tree(
                    "copy",
                    &expected,
                    of_life(json!({"task":task,"user":user,"purpose":purpose,"at":head})),
                )?
            } else if purpose == "custom"
                && record["asked"]["request"]["env"]["about"]["head"]
                    .as_str()
                    .is_some_and(|p| p != head)
            {
                expected.push_str("=test");
                self.change_tree(
                    "copy",
                    &expected,
                    of_life(json!({"task":task,"user":user,"purpose":"test","at":head})),
                )?
            } else if let Some(base) = record[if purpose == "ready" {
                "ready_main"
            } else {
                "base"
            }]
            .as_str()
            {
                crate::check_head(base)?;
                base_sha = Some(base.to_owned());
                let merge = json!({"head":head,"base":base});
                let trees = self.listed()?;
                let worked = trees
                    .as_array()
                    .context("invalid tree list")?
                    .iter()
                    .any(|t| {
                        let same_place = t["key"] == expected
                            || (t["host"] == self.cfg.host
                                && t["task"] == task
                                && t["kind"] == "task");
                        same_place && (record["gate_place"] != true || !t["user"].is_null())
                    });
                if worked {
                    expected.push_str("=gate");
                    self.change_tree(
                        "copy",
                        &expected,
                        of_life(json!({"task":task,"user":user,"purpose":"gate","merge":merge})),
                    )?
                } else {
                    self.change_tree(
                        "make",
                        &expected,
                        of_life(json!({"task":task,"user":user,"create":{"kind":"implement","title":""},"merge":merge})),
                    )?
                }
            } else {
                self.change_tree(
                    "make",
                    &expected,
                    of_life(json!({"task":task,"user":user,"at":head})),
                )?
            }
        };
        ensure!(result["key"] == expected, "tree gave another checkout");
        if let Some(opening) = result["opening"].as_str().filter(|_| !main) {
            let mut openings = self.openings.lock().unwrap();
            openings.insert(id.into(), opening.into());
        }
        let dir = self.checkout_dir(&result)?;
        // tree has named the place of a new checkout only now.
        self.settle(&dir)?;
        let src = format!("{dir}/src");
        self.fetch_main(&src, repo, cancel)?;
        if main {
            self.git(&src, &["merge-base", "--is-ancestor", head, "origin/main"])?;
            ensure!(
                self.git(&src, &["rev-parse", "HEAD"])? == head,
                "tree is not at requested main head"
            );
        }
        if record["purpose"] == "custom"
            && let Some(parent) = record["asked"]["request"]["env"]["about"]["head"].as_str()
        {
            self.git(&src, &["merge-base", "--is-ancestor", parent, head])?;
        }
        let cold = gates::cold(record);
        let (build, slot, slot_reason) = self.select_build_slot(&dir, id, cold)?;
        let ws = self.tree_workspace(&dir, id, build, base_sha)?;
        Ok((ws, expected, slot, slot_reason))
    }

    fn tree_workspace(
        &self,
        dir: &str,
        id: &str,
        build: String,
        base_sha: Option<String>,
    ) -> Result<Workspace> {
        let ws = Workspace {
            src: format!("{dir}/src"),
            build,
            tmp: format!("{dir}/tmp/{id}"),
            job: Some(dir.to_owned()),
            clone: None,
            slot: true,
            base_sha,
        };
        self.workspaces
            .lock()
            .unwrap()
            .insert(id.into(), ws.clone());
        self.prepare_tree(&ws.build, &ws.tmp)?;
        Ok(ws)
    }

    pub(crate) fn version(&self, src: &str, dir: &str) -> Result<String> {
        self.version_at(src, dir, "HEAD")
    }

    pub(crate) fn version_at(&self, src: &str, dir: &str, rev: &str) -> Result<String> {
        crate::history::version_at(dir, rev, |args| self.git(src, args))
    }

    // A Ready result can pre-empt a gate checkout only when the merge
    // would keep the exact tree that passed, against this exact base.
    // The policy version keeps a key written before base markers bound
    // Ready reuse (hgl-ai#2913), or before the change chose the target
    // (hgl-ai#2688), from answering a gate. The base pins a reviewed plan.
    // `checks`: see `checks_choice`.
    pub(crate) fn ready_key(&self, b: &Value, base: &str, checks: &Value) -> Option<String> {
        let policy = if b["repo"] != crate::unit::HOME && ready_can_answer_full_gate(b) {
            "ready.v6"
        } else {
            "ready.v5"
        };
        let mut input = json!([policy, self.ready_input(b, base, checks)?]);
        // A pass from before hgl-ai#3595 has no plan of the tests, and `full` decides it.
        if b["unit"] == crate::unit::REPOSITORY {
            let full = b["full"] == true;
            input
                .as_array_mut()
                .unwrap()
                .push(json!({"plan":1,"full":full}));
        }
        // Older checks passes did not run compile with the trusted proof input.
        if driver::checks_unit(b["repo"].as_str().unwrap_or_default(), b["unit"].as_str()) {
            input
                .as_array_mut()
                .unwrap()
                .push(json!({"checks_proof":1}));
        }
        Some(hex::encode(Sha256::digest(input.to_string())))
    }

    pub(crate) fn ready_input(&self, b: &Value, base: &str, checks: &Value) -> Option<Value> {
        if b["unit"] == "release"
            || b["cold"] == true
            || b["measurement"] == true
            || !b["steps"].is_null()
        {
            return None;
        }
        Some(json!([
            b["repo"],
            b["unit"],
            b["head"],
            base,
            self.cfg.host,
            self.exec.kind(),
            self.platform(),
            self.cfg.toolchain,
            self.cfg.sdk,
            checks,
            self.cfg.rust_default,
            self.exec.hgraph_inventory(),
            b["keep_going"] == true
        ]))
    }

    pub(crate) fn processors(&self) -> usize {
        self.site_processors.unwrap_or(usize::MAX)
    }

    fn check_jobs(&self, recipe: &Recipe) -> Result<()> {
        if let Some(host) = &self.admission {
            host.check_jobs(recipe, self.exec.platform())
        } else {
            let processors = self.processors();
            self.serial_jobs.read().unwrap().check_recipe(
                recipe,
                self.exec.platform(),
                &self.arch,
                processors,
            )
        }
        .map_err(anyhow::Error::msg)
    }

    fn read_recipe(&self, ws: &Workspace, unit: &str, compiling: bool) -> Result<Recipe> {
        let text = self.git(
            &ws.src,
            &[
                "show",
                &format!("HEAD:{}", crate::unit::path(unit, "recipe.toml")),
            ],
        )?;
        let recipe = if compiling {
            Recipe::compile_candidate(&text)
        } else {
            Recipe::parse(&text)
        }
        .map_err(crate::recipe::RecipeError::told)?;
        ensure!(
            recipe.unit.as_deref() == Some(unit),
            "recipe names another unit"
        );
        Ok(recipe)
    }
    /// `programs`: those of `units/checks` that can judge it, the newest last.
    pub fn prepare(
        &self,
        record: &Value,
        programs: &[Landed],
        cancel: &Cancel,
    ) -> Result<Prepared> {
        self.prepare_as(record, programs, cancel, false)
    }

    pub(crate) fn prepare_as(
        &self,
        record: &Value,
        programs: &[Landed],
        cancel: &Cancel,
        reader: bool,
    ) -> Result<Prepared> {
        let packed = Value::Null;
        let b = request::asked_body(&record["asked"]);
        let head = field(record, "head")?;
        let unit = field(record, "unit")?;
        let id = field(record, "id")?;
        let repo = field(record, "repo")?;
        let purpose = field(record, "purpose")?;
        // An older builder accepted what a request is refused for now.
        request::check_tests(b)
            .map_err(|e| InvalidSteps(crate::recipe::RecipeError::Invalid(e.to_string())))?;
        let (mut ws, tree_key, slot, slot_reason) = if reader {
            self.read_gate(record)?
        } else {
            match self.take_slot(record, cancel) {
                Err(e) if e.is::<ready::Refused>() && purpose == "ready" => {
                    return Err(self
                        .conflict(record, field(record, "ready_main")?, cancel)?
                        .into());
                }
                taken => taken?,
            }
        };
        let mut meta = Meta {
            slot: Some(slot),
            slot_reason,
            builder_job: true,
            id: id.into(),
            repo: repo.into(),
            head: Some(head.into()),
            base: if purpose == "ready" {
                ws.base_sha.clone()
            } else {
                record["base"].as_str().map(String::from)
            },
            base_sha: ws.base_sha.clone(),
            host: self.cfg.host.clone(),
            issue: b["issue"].as_u64().filter(|&i| i > 0),
            requester: b["requester"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from),
            ..Default::default()
        };
        let sha = self.git(&ws.src, &["rev-parse", "HEAD"])?;
        let tree = self.git(&ws.src, &["rev-parse", "HEAD^{tree}"])?;
        driver::verify_input(self.exec.as_ref(), &ws, &meta, &sha, &tree)
            .map_err(|_| anyhow::anyhow!("tree failed checkout proof"))?;
        if matches!(purpose, "artifact" | "release") {
            meta.base_sha = Some(head.into());
        }
        let fetched_main = self.git(&ws.src, &["rev-parse", "origin/main"])?;
        let main = if let Some(base) = &ws.base_sha {
            base.clone()
        } else if matches!(purpose, "artifact" | "release") {
            head.to_owned()
        } else if let Some(main) = record["resolved"]["main"].as_str() {
            // The former builder of this build chose it. Main only goes on from there.
            crate::check_head(main)?;
            let landed = ["merge-base", "--is-ancestor", main, fetched_main.as_str()];
            ensure!(
                main == fetched_main || self.exec.git(&ws.src, &landed).is_ok_and(|out| out.ok),
                "the main that the former builder of this build used is not on main"
            );
            main.to_owned()
        } else {
            fetched_main.clone()
        };
        let main = main.as_str();
        let proof = matches!(purpose, "gate" | "ready");
        let judge = (repo == crate::unit::HOME)
            .then(|| self.judge(&ws, main, programs))
            .transpose()?;
        let train = if let Some(judge) = judge.as_ref().filter(|_| proof) {
            let tip = (purpose == "gate" && sha == head).then_some((head, meta.issue));
            self.check_target(&ws, (unit, purpose), main, &tree, judge, tip)?
        } else {
            false
        };
        let version = self.version(&ws.src, &crate::unit::dir(unit))?;
        let files = (purpose == "artifact")
            .then(|| self.landed_files(&ws.src, unit, head))
            .transpose()?;
        let package = crate::unit::package(unit);
        let reviewed = if self.planned_by_main(&ws.src, repo, unit, main)? {
            let plan = self.reviewed(&ws.src, repo, unit, main, true)?;
            ensure!(
                !matches!(purpose, "artifact" | "release"),
                "{unit} has no artifact on main"
            );
            ensure!(
                !proof || b["steps"].is_null(),
                "a gate or Ready build of {unit} runs every step"
            );
            self.follows(&ws.src, unit, &plan)?;
            Some(plan)
        } else {
            None
        };
        let compiling = b["compile_only"].is_object();
        let (landed, candidate) = match &reviewed {
            Some(plan) => (plan.recipe.clone(), plan.recipe.clone()),
            None => (
                self.landed_recipe(&ws.src, repo, unit, main, false)?,
                self.read_recipe(&ws, unit, compiling)?,
            ),
        };
        ensure!(candidate.repo == repo, "wrong candidate recipe repository");
        self.check_jobs(&candidate)?;
        // A proof reads the change's, so that none lands which no artifact could be built by.
        if stamped(repo, purpose) || proof && repo == crate::unit::HOME {
            self.keeps_stamp(&ws.src, unit, [&candidate, &landed])?;
        }
        let omissions = candidate.left_out.clone();
        // A head-only Ready prepares the merge base as its comparison base,
        // independent of whether whole-repository path selection later succeeds (a failed
        // diff drops `compared` and runs all steps, which must still receive the resolved
        // base so strict guards run). Record it in `base`, leaving `base_sha` absent
        // because this checkout is the original head (hgl-ai#5687).
        if purpose == "ready"
            && ws.base_sha.is_none()
            && let Some(base) = self.merge_base(&ws, main)?
        {
            ws.base_sha = Some(base.clone());
            meta.base = Some(base);
        }
        let kept_full = compile::kept_full(b);
        let whole = ((!compiling || kept_full) && whole::planned(unit, purpose))
            .then(|| {
                self.plan_whole(
                    &ws,
                    &landed,
                    &candidate,
                    main,
                    (b["full"] == true, purpose.into()),
                )
            })
            .transpose()?;
        let pins = pins::moved(&landed, &candidate);
        let mut recipe = if matches!(purpose, "iterate" | "custom") {
            candidate
        } else {
            // Both gate and Ready take only matching dependency revisions
            // from the checkout before computing the recipe revision.
            let mut recipe = landed.clone();
            pins::take(&mut recipe, &pins);
            recipe
        };
        ensure!(recipe.repo == repo, "wrong recipe repository");
        if !matches!(purpose, "iterate" | "custom") {
            self.check_jobs(&recipe)?;
        }
        let recipe_rev = digest(&serde_json::to_vec(&recipe)?);
        meta.recipe_rev = Some(recipe_rev);
        if let Some(rev) = b["recipe_rev"].as_u64() {
            ensure!(rev == recipe_rev, "stale recipe");
        }
        if let Some(rev) = record["resolved"]["recipe_rev"].as_u64() {
            ensure!(
                rev == recipe_rev,
                "the recipe is not the one that the former builder of this build used"
            );
        }
        if proof {
            self.pins_landed(&ws, &pins, cancel)?;
        }
        let eligible = matches!(purpose, "artifact" | "release" | "gate" | "ready");
        let current_recipe = eligible
            && pins.is_empty()
            && (main == fetched_main || {
                let latest = self.landed_recipe(&ws.src, repo, unit, &fetched_main, false);
                latest.is_ok_and(|active| active == recipe)
            });
        let platform = self.exec.platform();
        let decisions: Vec<_> = recipe
            .left_out
            .iter()
            .filter(|o| landed.left_out.contains(o) && omissions.contains(o))
            .cloned()
            .collect();
        // Platform applicability belongs to the landing settings. An
        // approved target/package omission remains a step in the receipt.
        recipe
            .steps
            .retain(|s| s.applies(platform) && s.on_arch(Some(&self.arch)));
        let left_out: std::collections::BTreeSet<_> = recipe
            .steps
            .iter()
            .filter(|s| omitted(&decisions, s, platform, Some(&self.arch)))
            .map(|s| s.name.clone())
            .collect();
        let gate_plan = kept_full.then(|| {
            compile::evidence(
                &recipe,
                whole.as_ref(),
                judge.is_some(),
                b,
                &tree,
                recipe_rev,
            )
        });
        let mut compile_archived = None;
        if compiling {
            compile::select_for(&mut recipe, b, platform, whole.as_ref())?;
            compile_archived = Some(compile::pin_packers(
                self,
                &ws.src,
                package,
                &mut recipe,
                platform,
                whole.as_ref(),
                b,
            )?);
            ensure!(
                recipe.steps.iter().all(|s| !left_out.contains(&s.name)),
                "compile step omitted"
            );
        }
        let without = record["without"].as_str();
        let custom = purpose == "custom";
        for step in &mut recipe.steps {
            ensure!(clean(Path::new(&step.cwd)), "invalid working directory");
            step.cwd = crate::unit::path(package, &step.cwd);
            if whole.is_none() {
                step.paths = None;
            }
        }
        if recipe.steps.is_empty() && b["steps"].is_array() {
            return Err(InvalidSteps(crate::recipe::RecipeError::Invalid(
                "no requested step runs on this platform".into(),
            ))
            .into());
        }
        ensure!(!recipe.steps.is_empty(), "no build steps for platform");
        // Checks read the whole candidate tree, including other units,
        // the root lock and every contract owner. Tree IDs also cover
        // merges of independent changes to the kit.
        let mut inputs = json!({"tree":tree,"left_out":left_out,"recipe":recipe_rev,
            "checks":judge.as_ref().map(|j| &j.identity),
            "kit":self.git(&ws.src,&["ls-tree","HEAD","--","kit"])?});
        // checks change judges the merge chain, even a member undone at the tip.
        if compiling {
            inputs["compile_only"] = json!({"planner":if kept_full {4} else {3},"base_sha":meta.base_sha,"quick_steps":b["compile_only"]["quick_steps"]});
        }
        if train {
            inputs["train"] = json!({"base":main, "tip":head});
        }
        // The stamp is an input too, so that no program without it, or with
        // another one, answers this build.
        let stamp = stamped(repo, purpose).then(|| version.clone());
        if let Some(commit) = &stamp {
            inputs["stamp"] = commit.clone().into();
        }
        // A marked step's result follows its exact comparison inputs, never
        // the tree alone. The driver decides the skip from the same options.
        let mut planning = compare::planning(b, purpose)?;
        if kept_full {
            planning.compile_only = false;
        }
        if let Some(base) = driver::checks_proof_base(&recipe, &ws, &planning, meta.builder_job)
            .map_err(anyhow::Error::msg)?
        {
            inputs["checks_proof_base"] = base.into();
        }
        if let Some(c) = compare::comparison(&recipe, &ws, id) {
            inputs["compare"] = c;
        }
        if let Some(input) = whole.as_ref().and_then(|w| w.input.as_ref()) {
            inputs["plan"] = input.clone();
        }
        // Separate both work and admission even if only tests.toml defers a step.
        let left_for_train = purpose == "ready"
            && whole.as_ref().map_or_else(
                || recipe.steps.iter().any(|s| s.train_only()),
                |w| w.left_for_train,
            );
        if left_for_train {
            inputs["left_for"] = json!("train");
        }
        // It is of main, so the tree does not cover it: neither its tests nor its scripts.
        if let Some(plan) = &reviewed {
            inputs["reviewed"] = plan.tree.clone().into();
        }
        let lane = LaneFacts {
            label: self.cfg.host.clone(),
            platform: platform.to_string(),
            arch: self.arch.clone(),
            sdks: self.cfg.sdk.clone(),
            sdk_commits: self.exec.hgraph_inventory().unwrap_or_default(),
            executor: self.exec.kind().into(),
            toolchains: BTreeMap::from([("toolchain".into(), self.cfg.toolchain.clone())]),
            ..Default::default()
        };
        let work_key = Identity::of(b, &inputs, &recipe, &lane, without, &packed).key();
        if let Some(whole) = &whole {
            // A repository gate's producer must prove the comparison even when
            // it had no effect on step selection. Artifact reuse uses the work key above.
            whole.bind_proof(&mut inputs, meta.base_sha.as_deref(), id);
        }
        // The original producer must itself be a gate for this task and tip.
        // Outside HOME there is no local target check, so use the batch marker
        // to isolate admission without changing the artifact work key.
        if purpose == "gate"
            && b["full"] == true
            && !compiling
            && (train || (repo != crate::unit::HOME && self.batch_tip(&ws.src, head)?))
        {
            inputs["train_gate"] = json!({
                "base":main, "tip":head, "checkout":sha,
                "pr":meta.issue, "issue":task_issue(record),
                "requester":b["requester"]
            });
        }
        let screen_batch = repo == crate::unit::HOME || ready_can_answer_full_gate(b);
        let ready_key = if purpose == "ready"
            && !left_for_train
            && (!screen_batch || !self.batch_tip(&ws.src, head)?)
            && compare::ready_reusable(&recipe, &ws)
            && whole.as_ref().is_none_or(|w| w.compared.is_some())
            && self
                .exec
                .git(&ws.src, &["merge-base", "--is-ancestor", main, "HEAD"])
                .is_ok_and(|out| out.ok)
        {
            self.ready_key(b, main, &self.checks_choice(repo, programs)?)
        } else {
            None
        };
        let log_dir = self.logs(&ws, id, meta.issue.is_some())?;
        // A build that moved away and came back has the files of its former attempt there.
        if record["moved"].is_array() && log_dir.exists() {
            fs::remove_dir_all(&log_dir)?;
        }
        fs::create_dir_all(&log_dir)?;
        self.install(&log_dir, "unit", unit.as_bytes())?;
        if !pins.is_empty() {
            self.install(&log_dir, pins::LOG, pins::log(&pins).as_bytes())?;
        }
        let mut env = driver::build_env(id, &ws);
        if let Some(commit) = &stamp {
            env.push((driver::STAMP_ENV.into(), commit.clone()));
        }
        // An explicitly isolated run also bypasses shared build caches.
        if slot == SlotUse::Cold && meta.slot_reason.is_none() {
            env.push(("HGL_AI_BUILD_COLD".into(), "1".into()));
        }
        if custom {
            let against = self
                .cfg
                .root
                .join("artifacts")
                .join(field(record, "artifact_source")?);
            ensure!(against.is_dir(), "named build artifacts missing");
            let path = self.inputs(&ws, &against, [""])?;
            env.push(("HGL_AI_ARTIFACTS".into(), path));
        }
        let mut known = None;
        if let Some(judge) = judge.filter(|_| {
            !compiling
                || generated_checks("gate").any(|c| compile::requested(b, &format!("checks-{c}")))
        }) {
            env.push((driver::known::CHECKS_ENV.into(), judge.path.clone()));
            if compiling {
                compile::add_quick_checks(&mut recipe, b, main)?;
            } else {
                add_checks(&mut recipe, purpose, main)?;
            }
            known = self.known_main(&ws, main, &tree, judge)?.map(Arc::new);
        }
        let mut only = planning.only.clone();
        if let Some(only) = &mut only {
            if planning.trigger != crate::build::Trigger::Manual {
                only.extend(
                    recipe
                        .steps
                        .iter()
                        .filter(|s| reserved_check(s))
                        .map(|s| s.name.clone()),
                );
            }
            recipe.plan(platform, Some(only)).map_err(InvalidSteps)?;
            recipe.steps.retain(|s| only.contains(&s.name));
        }
        let identity = Identity::of(b, &inputs, &recipe, &lane, without, &packed);
        ensure!(
            without.is_none_or(|n| n == "pack" || recipe.steps.iter().any(|s| s.name == n)),
            "unknown omitted step"
        );
        let serial_sdk_jobs = if self.admission.is_none() {
            let processors = self.processors();
            let rules = self.serial_jobs.read().unwrap();
            rules
                .set_jobs(&mut recipe, platform, &self.arch, processors)
                .map_err(anyhow::Error::msg)?;
            Some(rules.jobs.min(processors))
        } else {
            None
        };
        let cxx_active = cxx_active(
            purpose,
            !pins.is_empty(),
            current_recipe,
            without,
            only.as_deref(),
        );
        let opts = Options {
            serial_sdk_jobs,
            left_out,
            without: without.map(str::to_owned),
            // Explicit steps are no implicit iteration; strict guards still need a base.
            only,
            plan: whole.as_ref().map(|w| w.steps.clone()),
            main: known,
            cxx_origin: Some(driver::CxxOrigin {
                url: self.cfg.git_urls.get(repo).cloned(),
                active: cxx_active,
            }),
            env,
            cargo: self.cargo_home(&ws)?,
            log_dir,
            git_urls: self.cfg.git_urls.clone(),
            keep_going: b["keep_going"] == true,
            admission: (self.admission.as_ref())
                .map(|a| a.build().of(Turn::of(purpose)).for_run(id)),
            measured_as: driver::peaks::scope(record),
            artifact_limit: self.artifact_limit.clone(),
            waits: self.cfg.waits.clone(),
            sdk_authority: self.sdk_authority(repo, unit, purpose),
            ..planning
        };
        Ok(Prepared {
            gate_plan,
            compile_archived,
            checked_base: main.to_owned(),
            work_key,
            ready_key,
            checkout: sha,
            tree,
            tree_key,
            ws,
            meta,
            recipe,
            opts,
            identity,
            version,
            stamp,
            files,
            packed,
            whole,
            reviewed,
        })
    }

    /// Whose installer pins may write the SDK cache (hgl-ai#3811). A build of main has its
    /// own. A proof of a whole repository has those of the recipe that `recipe activate`
    /// installed from main, never the change's.
    fn sdk_authority(&self, repo: &str, unit: &str, purpose: &str) -> driver::SdkAuthority {
        if matches!(purpose, "artifact" | "release") {
            return driver::SdkAuthority::Current;
        }
        if !whole::planned(unit, purpose) {
            return Default::default();
        }
        fs::read_to_string(self.cfg.installed_recipes(repo).join(unit))
            .ok()
            .and_then(|text| Recipe::parse(&text).ok())
            .filter(|r| r.repo == repo && r.unit.as_deref() == Some(unit))
            .filter(|r| r.steps.iter().any(driver::needs_hgraph) && r.hgraph_repo().is_some())
            .map_or_else(Default::default, |r| driver::SdkAuthority::Active(r.into()))
    }

    pub fn execute_job(
        &self,
        job: &Prepared,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&Summary),
    ) -> Result<Summary> {
        self.execute_with_progress(job, cancel, &mut |s, _| progress(s))
    }

    /// The builder packs even when a recipe step already used the name `pack`.
    pub(crate) fn execute_with_progress(
        &self,
        job: &Prepared,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&Summary, bool),
    ) -> Result<Summary> {
        let mut start = driver::start(
            &job.meta,
            self.exec.as_ref(),
            &job.opts.log_dir,
            BuildStatus::Running,
        );
        let synthetic = !job.recipe.steps.iter().any(|s| s.name == "pack");
        let total = (job.recipe.steps.len() + usize::from(synthetic)) as u32;
        start.total_steps = None;
        progress(&start, false);
        // The packing below is a step that runs, also where the plan left out the
        // recipe's own `pack`.
        let without = job.opts.without.as_deref() == Some("pack");
        let left_out = job.whole.is_some()
            && !job.opts.left_out.contains("pack")
            && (job.opts.plan.as_ref())
                .and_then(|plan| plan.get("pack"))
                .is_some_and(|p| p.is_skipped());
        let packs = u32::from(!without && (synthetic || left_out));
        let counted = |s: &Summary| Summary {
            total_steps: s.total_steps.map(|n| n + packs),
            ..s.clone()
        };
        let (driven, cxx_candidate) = driver::drive_for_pack(
            self.exec.as_ref(),
            &job.ws,
            &job.recipe,
            &job.meta,
            &job.opts,
            cancel,
            &mut |s| progress(&counted(s), false),
        );
        let mut summary = driven.summary;
        let runs = counted(&summary).total_steps;
        if driven.unreachable {
            let last = counted(&summary);
            // For the readers of its logs. The record can miss this one: the error has it too.
            progress(&last, false);
            return Err(Unsupervised(Box::new(last)).into());
        }
        summary.total_steps = Some(total);
        let running = |s: &Summary| Summary {
            total_steps: runs,
            ..s.clone()
        };
        // The tester reads the packed tests.toml, from a step that passed. Where the plan
        // left out the recipe's own `pack`, the packing below is that row.
        if job.whole.is_some() && summary.status == BuildStatus::Pass {
            summary.steps.retain(|s| {
                s.name != "pack"
                    || s.status != crate::build::StepStatus::Skipped
                    || s.reason.is_some()
            });
        }
        if synthetic && (summary.status != BuildStatus::Pass || without) {
            let mut row = crate::build::StepSummary::new("pack", crate::build::StepStatus::Skipped);
            row.reason = Some(
                if without {
                    "left out by the override (without)"
                } else {
                    "build did not pass"
                }
                .into(),
            );
            summary.steps.push(row);
            progress(&running(&summary), false);
        } else if summary.status == BuildStatus::Pass
            && !without
            && !summary
                .steps
                .iter()
                .any(|s| s.name == "pack" && s.status == crate::build::StepStatus::Skipped)
        {
            let adds = !summary.steps.iter().any(|s| s.name == "pack");
            let mut start = running(&summary);
            if adds {
                start.steps.push(crate::build::StepSummary::new(
                    "pack",
                    crate::build::StepStatus::Running,
                ));
            }
            progress(&start, true);
            if let Err(error) = crate::pack::pack(self, job, &mut summary, cancel) {
                // Its own files and copies are the builder's, not the change's.
                let host = error.is::<crate::exec::HostFault>() || error.is::<std::io::Error>();
                let (step, build) = if host {
                    (crate::build::StepStatus::NotRun, BuildStatus::NotRun)
                } else {
                    (crate::build::StepStatus::Fail, BuildStatus::Fail)
                };
                let mut row = crate::build::StepSummary::new("pack", step);
                row.reason = Some(crate::redact::single_line(&error.to_string(), 240));
                if let Some(pack) = summary.steps.iter_mut().find(|s| s.name == "pack") {
                    pack.status = row.status;
                    pack.reason = row.reason;
                } else {
                    summary.steps.push(row);
                }
                summary.status = build;
                summary.total_steps = Some(summary.steps.len() as u32);
            }
            if adds {
                progress(&running(&summary), false);
            }
        }
        if let Some(candidate) = cxx_candidate {
            summary.cxx_cache_unsaved = candidate.finish(&job.ws, summary.status, cancel);
        } else if summary.status != BuildStatus::Pass {
            summary.cxx_cache_unsaved = None;
        }
        self.save_met(job)?;
        crate::store::write_builder_final(&job.opts.log_dir, &summary, 0)?;
        Ok(summary)
    }
}

#[derive(serde::Serialize, Deserialize)]
pub(crate) struct LogLocation {
    pub dir: PathBuf,
    pub checkout: Option<String>,
}

impl Lane {
    fn install(&self, dir: &Path, name: &str, data: &[u8]) -> Result<()> {
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(data)?;
        file.persist(dir.join(name))?;
        Ok(())
    }
    pub fn remember_log(&self, id: &str, path: &Path) -> Result<()> {
        self.remember_log_at(id, path, None)
    }
    pub(crate) fn remember_log_at(
        &self,
        id: &str,
        path: &Path,
        checkout: Option<&str>,
    ) -> Result<()> {
        crate::build::check_build_id(id)?;
        let location = LogLocation {
            dir: path.to_owned(),
            checkout: checkout.map(str::to_owned),
        };
        self.install(
            &self.cfg.root.join("log-index"),
            id,
            &serde_json::to_vec(&location)?,
        )
    }
    pub fn log_dir(&self, id: &str) -> Result<PathBuf> {
        Ok(self.log_location(id)?.dir)
    }
    pub(crate) fn log_location(&self, id: &str) -> Result<LogLocation> {
        crate::build::check_build_id(id)?;
        let saved = fs::read_to_string(self.cfg.root.join("log-index").join(id))
            .context("log unavailable")?;
        if saved.starts_with('{') {
            return Ok(serde_json::from_str(&saved)?);
        }
        // Older entries contain only the directory.
        Ok(LogLocation {
            dir: saved.into(),
            checkout: None,
        })
    }
    pub fn refresh_recipe(&self, repo: &str, unit: &str) -> Result<()> {
        ensure!(crate::recipe::name_ok(unit), "bad unit");
        ensure!(hgl_ai_kit::hub::is_repo(repo), "invalid repository");
        // No build has this id. The marker keeps it until the checkout is free, also over
        // a restart.
        let id = crate::build::new_build_id();
        let (marker, _held) = self.hold_shell_marker(&id)?;
        let build = (|| -> Result<()> {
            let result = self.change_tree(
                "make",
                &format!("{}={repo}", self.cfg.host),
                json!({"user":{"kind":"build","build":id},"kind":"main","repo":repo}),
            )?;
            let dir = self.checkout_dir(&result)?;
            self.settle(&dir)?;
            let src = &format!("{dir}/src");
            self.fetch_main(src, repo, &Cancel::default())?;
            let head = self.git(src, &["rev-parse", "origin/main"])?;
            crate::check_head(&head)?;
            self.landed_recipe(src, repo, unit, &head, true)?;
            Ok(())
        })();
        if self.free_owned(&id)? {
            fs::remove_file(marker)?;
        }
        build
    }
    fn landed_recipe(
        &self,
        src: &str,
        repo: &str,
        unit: &str,
        rev: &str,
        refresh: bool,
    ) -> Result<Recipe> {
        ensure!(crate::recipe::name_ok(unit), "bad unit");
        let file = if self.planned_by_main(src, repo, unit, rev)? {
            self.reviewed(src, repo, unit, rev, !refresh)?;
            format!("{}/recipe.toml", crate::unit::plan(repo, unit))
        } else {
            crate::unit::path(unit, "recipe.toml")
        };
        let object = self.git(src, &["rev-parse", &format!("{rev}:{file}")])?;
        crate::check_head(&object)?;
        // By Git object, so units of one name in two repositories do not meet here.
        let dir = self.cfg.root.join("recipes").join(unit);
        let text = if !refresh && let Ok(text) = fs::read_to_string(dir.join(&object)) {
            text
        } else {
            let text = self.git(src, &["cat-file", "blob", &object])?;
            self.install(&dir, &object, text.as_bytes())?;
            text
        };
        self.placement_recipe(src, repo, unit, rev, refresh, &text)
    }

    /// Install metadata for every routing peer. Only the execution host
    /// checks the processor count when it prepares the selected recipe.
    fn placement_recipe(
        &self,
        src: &str,
        repo: &str,
        unit: &str,
        rev: &str,
        refresh: bool,
        text: &str,
    ) -> Result<Recipe> {
        let r = Recipe::parse(text).map_err(crate::recipe::RecipeError::told)?;
        ensure!(r.unit.as_deref() == Some(unit), "recipe names another unit");
        // Its approvals to leave a step out count for the repository that it names.
        ensure!(r.repo == repo, "recipe names another repository");
        if refresh {
            let snapshot = self.cfg.root.join("placement").join(rev);
            crate::check_head(rev)?;
            if unit == "release" {
                let versions = self.package_versions(src, rev)?;
                self.install(&snapshot, "packages.json", &serde_json::to_vec(&versions)?)?;
            }
            self.install(&snapshot, unit, text.as_bytes())?;
            self.install(&self.cfg.installed_recipes(repo), unit, text.as_bytes())?;
        }
        Ok(r)
    }
}

/// Whether a build runs the unmodified active recipe of current `main` and may
/// contribute a C++ cache candidate (hgl-ai#5707). Proofs (`gate`, `ready`) and
/// main builds (`artifact`, `release`) run main's landed recipe; `iterate` and
/// `custom` run the checkout's own recipe. Moved `[[git]]` pins, a recipe that
/// differs from fetched `origin/main`, omitted steps (`without`), or explicit
/// step subsets (`only`) disqualify publication.
pub(crate) fn cxx_active(
    purpose: &str,
    pins_moved: bool,
    current_recipe: bool,
    without: Option<&str>,
    only: Option<&[String]>,
) -> bool {
    matches!(purpose, "artifact" | "release" | "gate" | "ready")
        && !pins_moved
        && current_recipe
        && without.is_none()
        && only.is_none()
}

/// Whether tree's `holder` is a valid user other than the build `owner`
/// (cmd.tree.free.v1). Tree's `error` is for a person and proves nothing.
fn other_user(holder: &Value, owner: &str) -> bool {
    let id = |kind: &str| holder[kind].as_str().unwrap_or_default();
    let only = |parts: &[&str]| {
        ["seat", "turn", "build", "run"]
            .iter()
            .all(|part| parts.contains(part) || holder.get(*part).is_none())
    };
    let is_build = |id| crate::build::check_build_id(id).is_ok();
    match holder["kind"].as_str() {
        Some("build") => only(&["build"]) && is_build(id("build")) && id("build") != owner,
        // A test run's id has the form of a build's.
        Some("run") => only(&["run"]) && is_build(id("run")),
        Some("turn") => {
            only(&["seat", "turn"])
                && is_turn_id(id("turn"))
                && serde_json::from_value::<hgl_ai_kit::hub::Seat>(holder["seat"].clone()).is_ok()
        }
        _ => false,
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
