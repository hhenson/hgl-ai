//! Packed runs use tester-owned storage for the lifetime of their task.
use crate::{
    build::check_build_id,
    cap::Method,
    config::{Figures, Peer},
    driver::{self, peaks},
    exec::{Cancel, Workspace, launch::Launcher, local::Local},
    live::Live,
    recipe::Recipe,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use hgl_ai_kit::{Answer, Draft, Hub, Reply, State, testing::player::Contracts};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg_attr(windows, path = "lane/windows_cleanup.rs")]
pub(crate) mod cleanup;
mod followed;
mod programs;
pub(crate) use programs::MissingPack;
#[cfg(unix)]
mod local;
#[cfg(any(target_os = "macos", all(unix, test)))]
mod memory_disk;
#[cfg(unix)]
pub(crate) mod resource;
#[cfg(unix)]
pub(crate) mod reuse;
pub(crate) mod scratch;
use followed::{Followed, InForce};

#[derive(Deserialize)]
pub struct Settings {
    pub host: String,
    pub root: PathBuf,
    /// The local builder's service root, set independently of any file offer.
    pub builder_root: Option<PathBuf>,
    #[serde(flatten)]
    pub figures: Figures,
    /// Where the figures are read again. Without it they stay as they are.
    #[serde(skip)]
    pub host_file: Option<PathBuf>,
    #[serde(default)]
    pub sdk: BTreeMap<String, String>,
    #[serde(default)]
    pub resources: crate::config::Builder,
    /// The directory in which a run's scratch lives. Without it that is inside `root`.
    /// Changing the directory requires restart.
    #[serde(default)]
    pub scratch: Option<PathBuf>,
}
impl Settings {
    #[cfg(unix)]
    fn local_builder(&self) -> Option<PathBuf> {
        let root = match &self.builder_root {
            Some(root) => root.clone(),
            None => {
                // install's worker_settings puts the two roots at build and test
                // under the base that holds the private service settings.
                let file = self.host_file.as_ref()?;
                let base = file.parent()?.parent()?;
                if file != &base.join("services/tester.toml") || self.root != base.join("test") {
                    return None;
                }
                base.join("build")
            }
        };
        (root.is_absolute()
            && !root
                .components()
                .any(|p| p == std::path::Component::ParentDir))
        .then_some(root)
    }

    fn check_scratch(&self) -> std::result::Result<(), String> {
        match &self.scratch {
            Some(dir) if !dir.is_absolute() => Err("scratch is not an absolute path".into()),
            _ => Ok(()),
        }
    }
}
#[cfg(test)]
pub(crate) type Play = Arc<
    dyn Fn(Value) -> futures::future::BoxFuture<'static, Result<crate::build::Summary>>
        + Send
        + Sync,
>;
pub struct Lane {
    pub cfg: Settings,
    /// The root as set and as the system names it.
    roots: Vec<PathBuf>,
    scratch: Option<scratch::Scratch>,
    #[cfg(all(test, feature = "integration"))]
    pub(crate) before_startup_clear: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Stands for the preparation and the steps of a run.
    #[cfg(test)]
    pub(crate) play: Mutex<Option<Play>>,
    /// Stands for the size in GiB of the disk in memory at the scratch directory.
    #[cfg(test)]
    pub(crate) disk_gib: Mutex<u32>,
    pub launcher: Launcher,
    /// Held while a run's directory is made, and while a task's empty one is removed.
    task_dirs: Mutex<()>,
    #[cfg(unix)]
    resources: resource::Copies,
    pub live: Arc<Live>,
    /// What this host runs.
    pub(crate) here: Peer,
    pub(crate) admission: Option<Arc<driver::admission::Host>>,
    /// The last look at the step pool, as the host's row shows it. Null before the first.
    memory: tokio::sync::watch::Sender<Value>,
    #[cfg(test)]
    pub(crate) after_memory_sample: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    step_times: Arc<Mutex<driver::times::StepTimes>>,
    // Those that this program was built with.
    contracts: Mutex<Contracts>,
    packs: programs::Packs,
    followed: Arc<Followed>,
    /// Looked up at the start, for every run.
    #[cfg(unix)]
    apple: Arc<crate::exec::apple::Host>,
}

#[derive(Debug, thiserror::Error)]
#[error("unknown build")]
pub(crate) struct UnknownBuild;

pub const BUILDS: &str = "doc.builder.build.";
const TESTS: &str = "artifacts/pack/tests.toml";
const INVENTORY: &str = "artifacts/@artifacts.txt";
/// Bound a remote or local inventory file read into memory.
const MAX_INVENTORY_BYTES: u64 = 64 << 20;
/// Builders can change during a transfer. Accept either bound on each reply.
const CHUNK: u64 = 64 << 10;
const LARGE: u64 = 512 << 10;
const BUILD_CONTRACT: &str = "doc.builder.build.v2";
const MAIN_CONTRACT: &str = "doc.builder.build.v5";

pub fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().with_context(|| format!("missing {k}"))
}
pub fn digest(input: &[u8]) -> u64 {
    u64::from_be_bytes(Sha256::digest(input)[..8].try_into().unwrap()) >> 1
}
/// What kind of error it is and where. The parser's own text quotes the value it refuses.
fn place(e: &serde_json::Error) -> String {
    let kind = format!("{:?}", e.classify()).to_lowercase();
    format!("{kind} error at line {} column {}", e.line(), e.column())
}
/// A custom selection from a gate build is still an ordinary run.
pub(crate) fn landing(r: &Value) -> bool {
    r["kind"] == "release" && r["purpose"] == "gate"
}

/// Whether a run is shared work: an artifact, release, nightly or main run and a
/// rehearsal are for no task, whatever their build says about its origin. A
/// custom request for the same artifact is its asker's own.
pub fn shared(r: &Value) -> bool {
    match r["kind"].as_str() {
        Some("custom") => false,
        Some("rehearsal" | crate::plan::fixed::KIND) => true,
        _ => matches!(
            r["purpose"].as_str(),
            Some("artifact" | "release" | "nightly")
        ),
    }
}
/// What a run is about. Without the copy, the request that the record keeps says it.
pub fn about(r: &Value) -> &Value {
    match &r["about"] {
        Value::Null => &r["asked"]["request"]["env"]["about"],
        about => about,
    }
}
/// The task a run is for, by the issue it names. A pull request's number is no
/// issue. Shared work is for no task ([`shared`]).
pub fn task(r: &Value) -> Option<Value> {
    let issue = about(r)["issue"].as_u64().filter(|_| !shared(r))?;
    Some(json!({"repo":r["repo"],"issue":issue}))
}

/// The contracts in this program, with the builder's record and every schema that it
/// refers to in words that the checker knows.
fn build_contracts() -> Result<Contracts> {
    let open = || {
        let mut open = Contracts::built()?;
        for id in [BUILD_CONTRACT, MAIN_CONTRACT] {
            let schema = open
                .schema(id)
                .ok_or(format!("no contract {id}"))?
                .to_owned();
            let problems = open.schemas.check_words(&schema);
            if !problems.is_empty() {
                return Err(problems.join(", "));
            }
        }
        Ok(open)
    };
    open().map_err(|e: String| anyhow::anyhow!("cannot check build documents: {e}"))
}

pub struct Prepared {
    pub exec: Local,
    pub ws: Workspace,
    pub recipe: Recipe,
    pub opts: driver::Options,
    pub meta: driver::Meta,
}

/// The host that has a build's artifacts: where the work was done, also for a build that
/// states another's.
fn artifact_host(build: &Value) -> Result<&str> {
    match build["reused"]["host"].as_str() {
        Some(host) => Ok(host),
        None => field(build, "host"),
    }
}

pub(crate) fn check_ready_build(r: &Value, b: &Value) -> Result<()> {
    ensure!(
        b["status"] == "pass"
            && b["purpose"] == "ready"
            && b["id"] == r["build"]
            && b["host"] == r["builder"]
            && artifact_host(b)? == field(b, "host")?
            && ["repo", "unit", "head", "platform", "arch"]
                .iter()
                .all(|k| r[k] == b[k]),
        "different placed Ready build or artifact host"
    );
    Ok(())
}

/// Why nothing may be stated of the build `b`, if its work is replaced.
pub(crate) fn replaced(b: &Value) -> Option<String> {
    let id = b["id"].as_str().unwrap_or_default();
    (!b["replaced"].is_null()).then(|| match b["replaced"]["by"].as_str() {
        Some(by) => format!("build replaced: {by} is in place of {id}"),
        None => format!("build replaced: {id}"),
    })
}

/// The same for `b`, which states the work of `maker`. A fence replaces that for its own
/// ask alone (`replaced.ready_run`): what another ask made from it stands.
pub(crate) fn source_replaced(b: &Value, maker: &Value) -> Option<String> {
    let ask = |b: &Value| {
        let request = &b["asked"]["request"];
        (request["env"]["id"].clone(), request["body"]["id"].clone())
    };
    let link = &maker["replaced"];
    let other = link["ready_run"].is_string() && link["override"].is_null();
    if other && ask(b) != ask(maker) {
        return None;
    }
    replaced(maker)
}

/// An artifact or a release build is of one version. An older tester did not save it.
pub(crate) fn check_version(r: &Value, b: &Value) -> Result<()> {
    ensure!(
        r["version"].is_null() || r["version"] == b["version"],
        "build is of another version than its event says"
    );
    Ok(())
}

#[derive(Debug)]
pub(crate) struct PackedRecipe {
    pub(crate) recipe: Recipe,
    pub(crate) revision: u64,
    bytes: Vec<u8>,
    mode: u64,
    taken: Option<String>,
}

pub(crate) enum ReleaseRecipe {
    Unchecked,
    /// Without a revision where the pack of a build without tests has no recipe.
    Empty(Vec<crate::build::StepSummary>, Option<u64>),
    Runnable(Box<PackedRecipe>),
}

#[derive(Debug)]
enum Part {
    #[cfg(unix)]
    File(local::Source),
    Data(u64, u64, Vec<u8>),
}

/// Reads the artifacts of one build.
struct Pieces<'a> {
    hub: &'a dyn Hub,
    lane: &'a Lane,
    build: &'a Value,
    #[cfg(unix)]
    builder_root: Option<PathBuf>,
    /// The request whose piece is here. The next one names it, and the builder then takes
    /// the piece off the hub (hgl-ai#3940).
    taken: Option<String>,
    /// Ask once only, and wait for no hub: for who goes on without the artifact.
    once: bool,
    /// A placed Ready may only copy a verified local file.
    local_only: bool,
    /// Holds the recipe, which then comes first, to the request before any other file.
    check: Option<RecipeCheck<'a>>,
    recipe: Option<PackedRecipe>,
    #[cfg(unix)]
    reported: BTreeSet<String>,
}

type RecipeCheck<'a> = Box<dyn Fn(&Path, &[&str]) -> Result<()> + Send + Sync + 'a>;

impl<'a> Pieces<'a> {
    fn of(hub: &'a dyn Hub, lane: &'a Lane, build: &'a Value) -> Self {
        Self {
            hub,
            lane,
            build,
            #[cfg(unix)]
            builder_root: lane.cfg.local_builder(),
            taken: None,
            once: false,
            local_only: false,
            check: None,
            recipe: None,
            #[cfg(unix)]
            reported: BTreeSet::new(),
        }
    }

    #[cfg(unix)]
    fn fallback(&mut self, why: &str) {
        if self.reported.insert(why.to_owned()) {
            tracing::info!(build = %self.build["id"], %why, "fetching artifact in pieces");
        }
    }

    #[cfg(unix)]
    fn refused(&mut self, why: anyhow::Error) {
        if self.reported.insert(why.to_string()) {
            tracing::warn!(build = %self.build["id"], %why, "refused local artifact, fetching in pieces");
        }
    }

    #[cfg(windows)]
    async fn range(&mut self, path: &str, offset: u64, _offer: bool) -> Result<Part> {
        ensure!(!self.local_only, "local Ready artifacts unavailable");
        let (_, value) = self.ask(path, offset, false).await?;
        Self::decode(&value, offset)
    }

    #[cfg(unix)]
    async fn range(&mut self, path: &str, offset: u64, offer: bool) -> Result<Part> {
        let host = artifact_host(self.build)?;
        let here = self.lane.cfg.host.as_str();
        let local = offer && offset == 0 && host == here && self.hub.host() == Some(here);
        if self.local_only {
            let root = self
                .builder_root
                .as_ref()
                .context("no local Ready builder root")?
                .clone();
            ensure!(local, "placed Ready needs a local artifact");
            let (sender, value) = self.ask(path, 0, true).await?;
            ensure!(
                sender.strip_prefix("builder.") == Some(host),
                "unconfirmed builder"
            );
            return Ok(Part::File(local::Source::open(
                &root, &value, self.build, path,
            )?));
        }
        if offer {
            if !local {
                self.fallback("different or unconfirmed host");
            } else if self.builder_root.is_none() {
                self.fallback("no trusted local builder root");
            }
        }
        let (sender, mut v) = self
            .ask(path, offset, local && self.builder_root.is_some())
            .await?;
        if local && let Some(root) = &self.builder_root {
            if v.get("data").is_some() {
                self.fallback("builder supplied bytes");
            } else {
                let source = if sender.strip_prefix("builder.") == Some(host) {
                    local::Source::open(root, &v, self.build, path)
                } else {
                    Err(anyhow::anyhow!("unconfirmed builder"))
                };
                match source {
                    Ok(source) => return Ok(Part::File(source)),
                    Err(e) => self.refused(e),
                }
                v = self.ask(path, offset, false).await?.1;
            }
        }
        Self::decode(&v, offset)
    }

    async fn ask(&mut self, path: &str, offset: u64, local: bool) -> Result<(String, Value)> {
        let (h, b) = (self.hub, self.build);
        let mut body = json!({"id":b["id"],"step":path,"bytes":format!("{offset}-{}", offset + LARGE),"large":true});
        if local {
            body["local"] = true.into();
        }
        if let Some(taken) = &self.taken {
            body["taken"] = taken.as_str().into();
        }
        let id = field(b, "id")?;
        // Without it the hub keeps a document of who took each piece (hgl-ai#4855).
        let host = artifact_host(b)?;
        let mut tries = 0;
        // A silence and a refusal of any kind are one case (hgl-ai#6615): each try is a new
        // request with its own ID, and the last one says why the read failed.
        loop {
            let ask = || async {
                let until = h.clock().now() + self.lane.artifact_wait();
                let ask = Draft::new("req.builder.artifact", body.clone()).host(host);
                Ok(h.request(ask, until).await?)
            };
            let answer = match self.once {
                true => ask().await?,
                false => crate::service::retry_unreachable(h, id, ask).await?,
            };
            let mut missing = false;
            let why = match answer {
                Answer::Reply(m) => {
                    let (asked, reply) = Reply::of(&m.body).context("invalid artifact reply")?;
                    match reply.state {
                        State::Done => {
                            let v = reply.value.context("missing artifact bytes")?;
                            self.taken = Some(asked);
                            return Ok((m.env.sender, v));
                        }
                        State::Refused => {
                            let reason = reply.with_reason().reason.unwrap_or_default();
                            missing = matches!(
                                reason.as_str(),
                                "no such artifact"
                                    | "no artifacts"
                                    | "No such file or directory (os error 2)"
                            );
                            let reason = crate::redact::single_line(&reason, 240);
                            format!("artifact unavailable: {reason}")
                        }
                        State::Accepted => bail!("invalid artifact reply"),
                    }
                }
                Answer::NoAnswer { .. } => "builder did not answer".to_owned(),
            };
            tries += 1;
            let most = match self.once {
                true => 1,
                false => self.lane.figures().artifact_tries,
            };
            if missing && tries >= most {
                return Err(anyhow::Error::new(MissingPack).context(format!(
                    "{why} (asked {tries} times, tester.artifact_tries)"
                )));
            }
            ensure!(
                tries < most,
                "{why} (asked {tries} times, tester.artifact_tries)"
            );
            tracing::warn!(%id, %path, tries, most, %why, "asking for the piece again");
        }
    }

    fn decode(v: &Value, offset: u64) -> Result<Part> {
        let size = v["size"].as_u64().context("invalid size")?;
        let mode = v["mode"].as_u64().context("invalid mode")?;
        let data = STANDARD.decode(field(v, "data")?)?;
        ensure!(
            size.checked_sub(offset).is_some_and(|left| [CHUNK, LARGE]
                .iter()
                .any(|&cap| data.len() as u64 == left.min(cap))),
            "incomplete artifact"
        );
        Ok(Part::Data(size, mode, data))
    }

    async fn read_bytes(
        &mut self,
        path: &str,
        max_bytes: u64,
        mut offer: bool,
        cancel: Option<&Cancel>,
    ) -> Result<(Vec<u8>, u64)> {
        let stop = Arc::new(tokio::sync::Notify::new());
        let _hook = cancel.map(|c| {
            let wake = stop.clone();
            c.hook(move || wake.notify_one())
        });
        let mut bytes = Vec::new();
        let mut expected = None;
        loop {
            ensure!(cancel.is_none_or(|c| !c.is_cancelled()), "ended");
            let at = bytes.len() as u64;
            let part = if cancel.is_some() {
                tokio::select! {
                    part = self.range(path, at, offer) => part?,
                    _ = stop.notified() => bail!("ended"),
                }
            } else {
                self.range(path, at, offer).await?
            };
            offer = false;
            let (size, mode, data) = match part {
                #[cfg(unix)]
                Part::File(source) => {
                    ensure!(source.size <= max_bytes, "inconsistent or oversized {path}");
                    match source.read_bytes(max_bytes) {
                        Ok(data) => (source.size, u64::from(source.mode), data),
                        Err(e) if self.local_only => return Err(e),
                        Err(e) => {
                            self.refused(e);
                            continue;
                        }
                    }
                }
                Part::Data(size, mode, data) => (size, mode, data),
            };
            ensure!(
                size <= max_bytes
                    && mode <= 0o777
                    && *expected.get_or_insert((size, mode)) == (size, mode),
                "inconsistent or oversized {path}"
            );
            bytes.extend(data);
            if bytes.len() as u64 == size {
                return Ok((bytes, mode));
            }
        }
    }

    async fn inventory(&mut self, cancel: Option<&Cancel>) -> Result<Vec<String>> {
        check_artifacts_total(self.build)?;
        if !has_cut_artifacts(self.build) {
            return inline_inventory(self.build);
        }
        let (bytes, _) = self
            .read_bytes(INVENTORY, MAX_INVENTORY_BYTES, true, cancel)
            .await?;
        parse_inventory(&bytes)
    }

    async fn offers_recipe(&mut self, cancel: Option<&Cancel>) -> Result<bool> {
        check_artifacts_total(self.build)?;
        if !has_cut_artifacts(self.build) {
            return Ok(inline_offers_recipe(self.build));
        }
        Ok(self
            .inventory(cancel)
            .await?
            .iter()
            .any(|path| path == TESTS))
    }

    /// The bytes and mode of the packed `tests.toml`, and the last piece taken.
    async fn read_tests(
        &mut self,
        known_offer: Option<bool>,
    ) -> Result<(Vec<u8>, u64, Option<String>)> {
        let offer = match known_offer {
            Some(offer) => offer,
            None => self.offers_recipe(None).await?,
        };
        let (bytes, mode) = self
            .read_bytes(TESTS, crate::recipe::MAX_BYTES, offer, None)
            .await?;
        Ok((bytes, mode, self.taken.take()))
    }
}

/// A recipe decides nothing for a unit that it does not name. `v` is a build or a run.
fn check_owner(recipe: &Recipe, v: &Value) -> Result<()> {
    ensure!(
        v["repo"] == recipe.repo && recipe.unit.as_ref().is_none_or(|u| v["unit"] == **u),
        "test recipe belongs to another unit"
    );
    Ok(())
}

fn check_run_recipe(recipe: &Recipe, r: &Value) -> Result<()> {
    check_owner(recipe, r)?;
    #[cfg(windows)]
    for step in &recipe.steps {
        // Names also become step log and report filenames.
        hgl_ai_kit::windows::validate(Path::new(&step.name))?;
        hgl_ai_kit::windows::validate(Path::new(&step.cwd))?;
    }
    Ok(())
}

/// The builder may keep more than a tester takes: each has its own limit.
fn oversized(path: &str, size: u64, most: u64, left: u64) -> String {
    let show = crate::cap::format_size;
    let used = match most - left {
        0 => String::new(),
        used => format!(", {} used", show(used)),
    };
    let path = crate::redact::single_line(path, 200);
    format!(
        "{path} ({}): this tester takes {} of one build (tester.build_artifacts_gib){used}",
        show(size),
        show(most)
    )
}

#[derive(Clone)]
struct Progress {
    send: tokio::sync::watch::Sender<Value>,
    file: usize,
    files: usize,
}

impl Progress {
    fn bytes(&self, bytes: u64, size: u64) {
        self.send
            .send_replace(json!({"file":self.file,"files":self.files,"bytes":bytes,"size":size}));
    }

    fn advance(&self, offset: &mut u64, len: usize, size: u64) {
        let previous = *offset;
        *offset += len as u64;
        // A slow hub only needs the latest count. Bound writes even on a fast one.
        if *offset >> 20 != previous >> 20 || *offset == size {
            self.bytes(*offset, size);
        }
    }
}

fn check_artifacts_total_in(obj: &Value) -> Result<()> {
    if let Some(total) = obj.get("artifacts_total") {
        let total = total
            .as_u64()
            .context("artifacts_total must be an integer")?;
        let count = match obj.get("artifacts") {
            None => 0,
            Some(v) => v.as_array().context("artifacts must be an array")?.len() as u64,
        };
        ensure!(
            total > count,
            "artifacts_total ({total}) must exceed artifacts length ({count})"
        );
    }
    Ok(())
}

/// Validate `artifacts_total` on every step and `first_attempt` of a summary.
pub(crate) fn check_artifacts_total(summary: &Value) -> Result<()> {
    if let Some(steps) = summary.get("steps").and_then(Value::as_array) {
        for step in steps {
            check_artifacts_total_in(step)?;
            if let Some(first) = step.get("first_attempt")
                && !first.is_null()
            {
                check_artifacts_total_in(first)?;
            }
        }
    }
    Ok(())
}

fn has_cut_artifacts(build: &Value) -> bool {
    build["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|row| row["status"] == "pass" && row.get("artifacts_total").is_some())
}

fn valid_artifact_path(path: &str) -> bool {
    path.starts_with("artifacts/")
        && !path.contains(['\\', '\0', '\r', '\n'])
        && path.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

/// Failed attempts and reserved resource archives never enter the writable test pack.
fn excluded_pack_artifact(path: &str) -> bool {
    path.starts_with("artifacts/@resource/")
        || path
            .strip_prefix("artifacts/")
            .and_then(|rest| rest.split('/').next())
            .is_some_and(|step| step.ends_with("@first"))
}

fn inline_inventory(build: &Value) -> Result<Vec<String>> {
    check_artifacts_total(build)?;
    let mut items = Vec::new();
    for row in build["steps"]
        .as_array()
        .context("missing inventory")?
        .iter()
        .filter(|row| row["status"] == "pass")
    {
        for item in row["artifacts"].as_array().into_iter().flatten() {
            let path = item.as_str().context("invalid artifact")?;
            if !excluded_pack_artifact(path) {
                items.push(path.to_owned());
            }
        }
    }
    Ok(items)
}

fn parse_inventory(bytes: &[u8]) -> Result<Vec<String>> {
    let text = std::str::from_utf8(bytes).context("artifact inventory is not UTF-8")?;
    let mut items = Vec::new();
    for line in text.lines() {
        ensure!(valid_artifact_path(line), "invalid artifact path");
        if !excluded_pack_artifact(line) {
            items.push(line.to_owned());
        }
    }
    Ok(items)
}

/// Give `recipe` a step for each of `names` that it lacks and whose program is in the
/// pack's `tests/`, which `packed` knows. The driver refuses a name that has neither.
fn add_packed(
    recipe: &mut Recipe,
    names: &[String],
    packed: impl Fn(&str) -> bool,
) -> Result<BTreeSet<String>> {
    let mut added = BTreeSet::new();
    let known: BTreeSet<_> = recipe.steps.iter().map(|s| s.name.clone()).collect();
    for name in names {
        if known.contains(name)
            || !crate::recipe::name_ok(name)
            || !(packed(name) || (cfg!(windows) && packed(&format!("{name}.exe"))))
        {
            continue;
        }
        let run = if cfg!(windows) {
            format!("./tests/{name}")
        } else {
            format!("tests/{name}")
        };
        recipe
            .steps
            .push(serde_json::from_value(json!({"name":name,"run":run}))?);
        added.insert(name.clone());
    }
    Ok(added)
}

/// Whether the recipe at `path`, with the programs in `listed`, has the tests that `r`
/// names. What is wrong with them needs no other file (hgl-ai#7431).
fn check_named(r: &Value, listed: &[&str], names: &[String], path: &Path) -> Result<()> {
    // The pack goes to the same volume. One that ignores case finds a program under
    // another spelling, as the look at the unpacked files will.
    let any_case = path.with_file_name("TESTS.TOML").try_exists()?;
    check_listed(r, listed, names, path, any_case)
}

fn check_listed(
    r: &Value,
    listed: &[&str],
    names: &[String],
    path: &Path,
    any_case: bool,
) -> Result<()> {
    let text = crate::recipe::read(path).context("unusable packed tests.toml")?;
    let mut recipe = Recipe::parse(&text)?;
    check_owner(&recipe, r)?;
    let spelled = |path: &str| match any_case {
        true => path.to_lowercase(),
        false => path.to_owned(),
    };
    let listed: BTreeSet<_> = listed.iter().copied().map(spelled).collect();
    add_packed(&mut recipe, names, |file| {
        listed.contains(&format!("artifacts/pack/tests/{file}"))
    })?;
    let platform = crate::build::Platform::current().context("unknown tester platform")?;
    let opts = driver::Options {
        release: r["kind"] == "release",
        only: Some(names.to_vec()),
        trigger: trigger(r)?,
        ..Default::default()
    };
    Ok(driver::check_names(&recipe, platform, &opts)?)
}

fn trigger(r: &Value) -> Result<driver::Trigger> {
    let asked = r.get("worktree_trigger").cloned();
    Ok(asked
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default())
}

fn run_scope(r: &Value, b: &Value, only: Option<Vec<String>>) -> Result<driver::Options> {
    let main = crate::plan::fixed::is(r);
    Ok(driver::Options {
        main: main.then(|| crate::plan::fixed::rows(r)).transpose()?,
        release: main || r["kind"] == "release",
        ready: r["purpose"] == "ready",
        train: landing(r),
        times: crate::plan::times(&r["times"])?,
        only,
        plan: crate::plan::test_plan(r, b)
            .cloned()
            .map(serde_json::from_value)
            .transpose()?,
        trigger: trigger(r)?,
        ..Default::default()
    })
}

/// Fingerprint the selected steps and recipe-wide execution settings.
pub(crate) fn timing_steps(recipe: &Recipe, r: &Value, b: &Value) -> Result<u64> {
    let opts = run_scope(r, b, crate::plan::selectors(r)?)?;
    let platform = crate::build::Platform::current().context("unknown tester platform")?;
    let plan = driver::plan(recipe, platform, &opts)?;
    let selected: Vec<_> = plan
        .rows
        .into_iter()
        .filter_map(|(step, how)| (!how.is_skipped()).then_some(step))
        .collect();
    let scope = (
        &recipe.env,
        &recipe.sources,
        &recipe.git_dependencies,
        &recipe.generated,
        selected,
    );
    Ok(digest(&serde_json::to_vec(&scope)?))
}

/// The rows of a plan that runs no step.
fn skipped_rows(plan: &driver::Plan<'_>, opts: &driver::Options) -> Vec<crate::build::StepSummary> {
    let rows = plan.rows.iter().enumerate();
    rows.map(|(index, (step, how))| driver::skipped_step(index, &step.name, *how, opts))
        .collect()
}

fn inline_offers_recipe(b: &Value) -> bool {
    b["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["status"] == "pass")
        .flat_map(|row| row["artifacts"].as_array().into_iter().flatten())
        .any(|path| path == TESTS)
}

async fn fetch(
    mut pieces: Pieces<'_>,
    dest: &Path,
    inputs: &mut BTreeMap<PathBuf, [u8; 32]>,
    cancel: &Cancel,
    send: &tokio::sync::watch::Sender<Value>,
) -> Result<u64> {
    let items = pieces.inventory(Some(cancel)).await?;
    fetch_items(pieces, dest, inputs, cancel, send, items).await
}

async fn fetch_items(
    mut pieces: Pieces<'_>,
    dest: &Path,
    inputs: &mut BTreeMap<PathBuf, [u8; 32]>,
    cancel: &Cancel,
    send: &tokio::sync::watch::Sender<Value>,
    mut items: Vec<String>,
) -> Result<u64> {
    if pieces.check.is_some() {
        items.sort_by_key(|path| path != TESTS);
    }
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    let most = u64::from(pieces.lane.figures().build_artifacts_gib) << 30;
    fetch_paths(&mut pieces, dest, inputs, cancel, send, &refs, most).await
}

async fn fetch_paths(
    pieces: &mut Pieces<'_>,
    dest: &Path,
    inputs: &mut BTreeMap<PathBuf, [u8; 32]>,
    cancel: &Cancel,
    send: &tokio::sync::watch::Sender<Value>,
    items: &[&str],
    most: u64,
) -> Result<u64> {
    ensure!(
        pieces.lane.here.runs(pieces.build),
        "no tester on this platform"
    );
    let initial_files = inputs.len();
    let mut bytes_left = most;
    let stop = Arc::new(tokio::sync::Notify::new());
    let wake = stop.clone();
    let _hook = cancel.hook(move || wake.notify_one());
    let files = items.len();
    for (index, &path) in items.iter().enumerate() {
        let progress = Progress {
            send: send.clone(),
            file: index + 1,
            files,
        };
        send.send_replace(json!({"file":index+1,"files":files}));
        ensure!(valid_artifact_path(path), "invalid artifact path");
        let target = dest.join(path);
        #[cfg(windows)]
        let _parent = {
            hgl_ai_kit::windows::validate(Path::new(path))?;
            hgl_ai_kit::windows::Directory::open(target.parent().unwrap(), true)?
        };
        #[cfg(unix)]
        fs::create_dir_all(target.parent().unwrap())?;
        let mut file = None;
        let mut offset = 0u64;
        let mut expected = None;
        let mut hash = Sha256::new();
        let mut offer = true;
        let digest = loop {
            ensure!(!cancel.is_cancelled(), "ended");
            let part = match (path, offset) {
                (TESTS, 0) => pieces
                    .recipe
                    .take()
                    .map(|recipe| Part::Data(recipe.bytes.len() as u64, recipe.mode, recipe.bytes)),
                _ => None,
            };
            let part = if let Some(part) = part {
                part
            } else {
                tokio::select! {
                    part = pieces.range(path, offset, offer) => part?,
                    _ = stop.notified() => bail!("ended")
                }
            };
            offer = false;
            let (size, mode, data) = match part {
                #[cfg(unix)]
                Part::File(source) => {
                    let size = source.size;
                    ensure!(
                        size <= bytes_left,
                        "{}",
                        oversized(path, size, most, bytes_left)
                    );
                    progress.bytes(0, size);
                    let (to, guard, report) = (target.clone(), cancel.clone(), progress.clone());
                    // Keep report inside the blocking task. On handover its
                    // sender keeps cleanup waiting even if the join is dropped.
                    match tokio::task::spawn_blocking(move || source.copy(&to, &guard, &report))
                        .await?
                    {
                        Ok(digest) => {
                            bytes_left -= size;
                            break digest;
                        }
                        Err(e) if pieces.local_only => return Err(e),
                        Err(e) => {
                            ensure!(!cancel.is_cancelled(), "ended");
                            pieces.refused(e);
                            continue;
                        }
                    }
                }
                Part::Data(size, mode, data) => (size, mode, data),
            };
            ensure!(
                mode <= 0o777 && *expected.get_or_insert((size, mode)) == (size, mode),
                "inconsistent artifact"
            );
            ensure!(
                size <= bytes_left,
                "{}",
                oversized(path, size, most, bytes_left)
            );
            if file.is_none() {
                file = Some(fs::File::create_new(&target)?);
                progress.bytes(0, size);
            }
            let out = file.as_mut().unwrap();
            out.write_all(&data)?;
            hash.update(&data);
            progress.advance(&mut offset, data.len(), size);
            if offset == size {
                bytes_left -= size;
                #[cfg(unix)]
                out.set_permissions(fs::Permissions::from_mode(mode as u32))?;
                break hash.finalize().into();
            }
        };
        if path == TESTS
            && let Some(check) = &pieces.check
        {
            check(&target, items)?;
        }
        inputs.insert(target, digest);
    }
    ensure!(inputs.len() > initial_files, "empty artifact");
    Ok(bytes_left)
}

impl Lane {
    pub fn new(cfg: Settings) -> Result<Self> {
        Self::with_method(cfg, Method::detect())
    }
    /// The lane of a service that runs `program`, whose file can be replaced while it serves.
    pub fn of_service(cfg: Settings, program: fs::File) -> Result<Self> {
        let mut lane = Self::new(cfg)?;
        let dir = lane.cfg.root.join("program");
        let kept = lane.launcher.keep_program(&dir, program);
        kept.context("cannot keep the tester's own program for its steps")?;
        Ok(lane)
    }
    pub fn with_method(cfg: Settings, method: Method) -> Result<Self> {
        Self::with_processors(
            cfg,
            method,
            std::thread::available_parallelism().map_or(usize::MAX, usize::from),
        )
    }
    pub(crate) fn with_processors(
        cfg: Settings,
        method: Method,
        processors: usize,
    ) -> Result<Self> {
        // Also without a pool, so that turning it on later cannot stop the start.
        let ram = driver::admission::physical_memory()?;
        Self::with_tools(
            cfg,
            method,
            (processors, ram),
            #[cfg(unix)]
            crate::exec::apple::Host::default(),
        )
    }
    /// On a host with `ram` bytes of memory.
    #[cfg(all(test, unix))]
    pub(crate) fn with_ram(cfg: Settings, ram: u64) -> Result<Self> {
        Self::with_tools(cfg, Method::Rlimit, (2, ram), Default::default())
    }
    /// `apple` is asked for its tools here. One that has its answer starts no process.
    fn with_tools(
        cfg: Settings,
        method: Method,
        (processors, ram): (usize, u64),
        #[cfg(unix)] apple: crate::exec::apple::Host,
    ) -> Result<Self> {
        ensure!(hgl_ai_kit::hub::is_host(&cfg.host), "invalid host");
        #[cfg(windows)]
        ensure!(cfg!(target_arch = "x86_64"), "tester requires Windows x64");
        let followed = Arc::new(Followed::new(&cfg, ram, processors).map_err(anyhow::Error::msg)?);
        let rustup = cfg.figures.rustup_check(|name| std::env::var(name).ok());
        tracing::info!(check = %rustup.line(), "toolchain of the steps");
        #[cfg(unix)]
        let apple = Arc::new(apple);
        #[cfg(unix)]
        apple.tools();
        #[cfg(unix)]
        if let Some(check) = apple.check() {
            tracing::info!(check = %check.line(), "compiler of the steps");
        }
        #[cfg(windows)]
        let _pin = hgl_ai_kit::windows::Directory::open(&cfg.root, true)?;
        #[cfg(unix)]
        fs::create_dir_all(&cfg.root)?;
        let root = cfg.root.canonicalize()?;
        let scratch = scratch::Scratch::new(&cfg, &root);
        let roots = vec![cfg.root.clone(), root];
        let records = cfg.root.join("records");
        let logs = cfg.root.join("logs");
        let admission = if cfg.resources.concurrency > 0 {
            let figures = followed.clone();
            Some(driver::admission::Host::native(
                false,
                #[cfg(target_os = "macos")]
                crate::exec::record::Records::new(records.clone()),
                processors,
                &cfg.root.join("ledger"),
                move || figures.read().rules.clone(),
            )?)
        } else {
            None
        };
        let launcher = Launcher::recorded(records, method);
        #[cfg(unix)]
        let launcher = {
            let figures = followed.clone();
            launcher.following_weight(move || figures.read().figures.cpu_weight)
        };
        // Not its size in memory: that is a figure, and each tester takes its own off the pool.
        let shared = (cfg.scratch.as_deref())
            .map(|dir| format!("{:016x}", digest(dir.as_os_str().as_encoded_bytes())));
        let beside = format!(
            "2 pool={} scratch={}",
            admission.is_some(),
            shared.as_deref().unwrap_or("none")
        );
        Ok(Self {
            live: Live::stating(&logs, beside),
            here: Peer::here(),
            launcher,
            task_dirs: Mutex::default(),
            #[cfg(unix)]
            resources: Default::default(),
            followed,
            #[cfg(unix)]
            apple,
            roots,
            scratch,
            #[cfg(all(test, feature = "integration"))]
            before_startup_clear: Mutex::default(),
            #[cfg(test)]
            play: Mutex::default(),
            #[cfg(test)]
            disk_gib: Mutex::default(),
            cfg,
            admission,
            memory: tokio::sync::watch::Sender::new(Value::Null),
            #[cfg(test)]
            after_memory_sample: Mutex::default(),
            step_times: Arc::new(Mutex::new(driver::times::StepTimes::default())),
            contracts: Mutex::new(build_contracts()?),
            packs: Default::default(),
        })
    }
    /// What two testers must have in common to work side by side in a roll: how they mark
    /// their runs and the commands that they lose, whether a pool counts the steps, and where the scratch is. A change of any of
    /// them waits until the earlier tester has ended. Without a pool the number of places
    /// does not matter: no run starts beside one that is held (`Line::held_back`).
    pub(crate) fn beside(&self) -> &str {
        self.live.stated()
    }
    /// Only after takeover. Even the write probe makes a temporary file.
    pub(crate) fn prepare_scratch(&self) {
        #[cfg(target_os = "macos")]
        memory_disk::prepare(&self.cfg);
        if let Some(check) = self.scratch_check() {
            tracing::info!(check = %check.line(), "scratch of the runs");
        }
    }
    /// Take the disk in memory that is mounted at the scratch directory off the pool, if it
    /// is larger than the settings say: an earlier tester can have made it (hgl-ai#8186).
    pub(crate) fn count_memory_disk(&self) -> Result<()> {
        if self.admission.is_none() {
            return Ok(());
        }
        let gib = self.memory_disk()?;
        self.followed.mounted(gib).map_err(|e| {
            anyhow::anyhow!("the disk in memory at the scratch directory has {gib} GiB: {e}")
        })
    }
    #[cfg(test)]
    fn memory_disk(&self) -> Result<u32> {
        Ok(*self.disk_gib.lock().unwrap())
    }
    #[cfg(all(target_os = "macos", not(test)))]
    fn memory_disk(&self) -> Result<u32> {
        memory_disk::size(&self.cfg).context("cannot tell the size of the scratch disk in memory")
    }
    #[cfg(not(any(target_os = "macos", test)))]
    fn memory_disk(&self) -> Result<u32> {
        Ok(0)
    }
    /// Where the scratch of the runs is, if that is set.
    pub(crate) fn scratch_check(&self) -> Option<hgl_ai_kit::Check> {
        self.scratch
            .as_ref()
            .map(|scratch| scratch.check(self.in_force_now().figures.scratch_free_gib))
    }
    /// The place of a run's scratch outside `root`, made anew. An error is why the run
    /// cannot start.
    pub(crate) fn place(&self, id: &str) -> Result<Option<scratch::Place>> {
        match &self.scratch {
            Some(scratch) => scratch.place(
                id,
                &self.cfg.root.canonicalize()?,
                self.figures().scratch_free_gib,
            ),
            None => Ok(None),
        }
    }
    /// Remove the scratch outside `root` of the run `id`, or of every run. After a cap
    /// that ended without its result a command may still use it, so it stays.
    pub(crate) fn clear_scratch(&self, id: Option<&str>) {
        if id.is_none() && !self.launcher.fenced() {
            let _ = fs::remove_dir_all(self.cfg.root.join("programs"));
        }
        #[cfg(unix)]
        if id.is_none() && !self.launcher.fenced() {
            let _ = fs::remove_dir_all(self.cfg.root.join(resource::STORE));
        }
        if let Some(scratch) = &self.scratch
            && !self.launcher.fenced()
        {
            #[cfg(all(test, feature = "integration"))]
            if id.is_none()
                && let Some(before_clear) = self.before_startup_clear.lock().unwrap().take()
            {
                before_clear();
            }
            scratch.clear(id);
        }
    }
    /// Call `then` with the names of this tester's directories, which no other host is
    /// told, the longest first. The scratch directory can come later, under a new name.
    pub(crate) fn with_roots<T>(&self, then: impl FnOnce(&[&Path]) -> T) -> T {
        let mut roots = self.roots.clone();
        roots.extend(self.scratch.iter().flat_map(scratch::Scratch::names));
        roots.sort_by_key(|root| std::cmp::Reverse(root.as_os_str().len()));
        roots.dedup();
        then(&roots.iter().map(PathBuf::as_path).collect::<Vec<_>>())
    }
    /// The settings in force, read again.
    fn in_force_now(&self) -> MutexGuard<'_, InForce> {
        self.followed.read()
    }
    /// The figures in force now.
    pub fn figures(&self) -> Figures {
        self.in_force_now().figures.clone()
    }
    pub(crate) fn progress_rate(&self) -> tokio::sync::watch::Receiver<u32> {
        self.followed.progress_rate()
    }
    /// The figures in force, for those who ask the running service.
    pub fn figures_check(&self) -> hgl_ai_kit::Check {
        let now = self.in_force_now();
        match now.refused {
            None => hgl_ai_kit::Check::ok("figures", now.to_string()),
            Some(_) => hgl_ai_kit::Check::warn(
                "figures",
                format!("{now}: the last good ones, the host file is refused"),
                "correct [tester] in the host file, the tester's log says why",
            ),
        }
    }
    /// Put what the rules document sets for this host in the place of the host file's step
    /// figures. A bad set changes nothing, and the answer is why.
    pub(crate) fn set_step_figures(&self, set: Value) -> std::result::Result<(), String> {
        self.followed.set(set)?;
        self.wake_steps();
        Ok(())
    }
    /// Have the waiting steps go by the figures as they are now. A step that asks has them
    /// already.
    pub(crate) fn wake_steps(&self) {
        if let Some(pool) = self.admission.clone() {
            // The pool's ledger is on disk.
            tokio::task::spawn_blocking(move || pool.reread());
        }
    }
    #[cfg(test)]
    pub(crate) fn script_pool(&mut self) -> impl Fn(u64) + use<> {
        self.admission
            .as_mut()
            .expect("a lane with a pool")
            .script()
    }
    /// The step pool takes steps from now on.
    pub(crate) fn open_pool(&self) {
        if let Some(pool) = &self.admission {
            pool.open();
        }
    }
    /// Look at the step pool, and log when its alarm begins and ends. Blocks.
    pub(crate) fn look_at_memory(&self) {
        let Some(pool) = &self.admission else {
            return;
        };
        let rules = self.in_force_now().rules.clone();
        let sampled = pool.memory();
        #[cfg(test)]
        let after = self.after_memory_sample.lock().unwrap().take();
        #[cfg(test)]
        if let Some(after) = after {
            after();
        }
        // Keep the figures locked until the sample is published: a change during the look
        // makes it stale, and the changed rules' own look replaces it.
        let in_force = self.in_force_now();
        if rules != in_force.rules {
            return;
        }
        let now = match sampled {
            Ok(memory) => {
                if memory.rules != in_force.rules {
                    return;
                }
                let now = memory.report(&self.cfg.host);
                if !memory.holders.is_empty() {
                    // Over time these say what share of the reservations is in use at once,
                    // also where `count_percent` changes while steps run.
                    tracing::info!(
                        reserved = %now["reserved_bytes"],
                        unscaled = %now["unscaled_bytes"],
                        fixed = %now["fixed_bytes"],
                        in_use = %now["in_use_bytes"],
                        growth = %now["growth_bytes"],
                        waiting = %now["waiting_steps"],
                        count_percent = memory.rules.count_percent,
                        "step memory"
                    );
                }
                Some(now)
            }
            Err(error) => {
                tracing::warn!(%error, "the memory of the step pool cannot be read");
                None
            }
        };
        let (now, turn) = driver::memory::follow(&self.memory.borrow(), now);
        match turn {
            Some(driver::memory::Turn::Begins) => {
                tracing::warn!(fix = %now["fix"], "{}", now["alarm"])
            }
            Some(driver::memory::Turn::Ends) => {
                tracing::info!("the alarm of the step memory is over")
            }
            None => {}
        }
        self.memory.send_replace(now);
    }
    pub(crate) fn memory(&self) -> tokio::sync::watch::Receiver<Value> {
        self.memory.subscribe()
    }
    /// Whether a step waits too long for memory that is only reserved.
    pub(crate) fn memory_check(&self) -> Option<hgl_ai_kit::Check> {
        const NAME: &str = "step memory";
        let now = self.memory.borrow().clone();
        let size = |v: &Value| v.as_u64().map_or("-".into(), crate::cap::format_size);
        now.is_object().then(|| match now["alarm"].as_str() {
            Some(alarm) => {
                hgl_ai_kit::Check::warn(NAME, alarm, now["fix"].as_str().unwrap_or_default())
            }
            None if now["unavailable"] == true => hgl_ai_kit::Check::warn(
                NAME,
                "the last look at the step pool failed",
                "the tester's log says why",
            ),
            None => hgl_ai_kit::Check::ok(
                NAME,
                format!(
                    "reserved {}, in use {}, waiting steps {}",
                    size(&now["reserved_bytes"]),
                    size(&now["in_use_bytes"]),
                    now["waiting_steps"]
                ),
            ),
        })
    }
    /// The step and failure figures in force by name, and the bytes of the pool, if there
    /// is one.
    pub(crate) fn step_figures(&self) -> (Value, Option<u64>) {
        let now = self.in_force_now();
        let mut report = now.rules.report();
        driver::figures::report_figures(&now.figures, &mut report);
        report["after_failure"] = json!(now.figures.after_failure);
        report["after_failure_minutes"] = json!(now.figures.after_failure_minutes);
        let pool = self.admission.as_ref().map(|_| now.rules.total);
        (report, pool)
    }
    /// Whether all steps are below one slice, whose weight [`Lane::weigh`] sets.
    #[cfg(unix)]
    pub(crate) fn has_slice(&self) -> bool {
        self.launcher.share().slice().is_some()
    }
    /// Give the slice of the steps the weight that the host file has now. Blocks.
    #[cfg(unix)]
    pub(crate) fn weigh(&self) {
        let weight = self.figures().cpu_weight;
        self.launcher.share().apply(weight);
    }
    /// How the steps share the processors, for those who ask the running service.
    #[cfg(unix)]
    pub(crate) fn weight_check(&self) -> hgl_ai_kit::Check {
        self.launcher.share().check(self.figures().cpu_weight)
    }
    #[cfg(unix)]
    pub(crate) fn cpu_weight_changes(&self) -> tokio::sync::watch::Receiver<u32> {
        self.followed.cpu_weight()
    }
    /// Told when a host-file edit changes the effective figures.
    pub(crate) fn step_figure_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.followed.changes()
    }
    pub(crate) fn pool(&self) -> Option<&Arc<driver::admission::Host>> {
        self.admission.as_ref()
    }
    /// The steps of later runs reserve what these records show that theirs used, and judge
    /// short steps after a failure by their usual duration here.
    pub(crate) fn learn<'a>(&self, runs: impl IntoIterator<Item = &'a Value> + Clone) {
        if let Some(pool) = &self.admission {
            pool.learn(peaks::Peaks::of(runs.clone(), &self.here));
        }
        self.step_times
            .lock()
            .unwrap()
            .merge(driver::times::StepTimes::of(
                runs,
                &self.cfg.host,
                &self.here,
            ));
    }
    /// Whether `r` always goes on after a failure, whatever the host's `after_failure` says:
    /// a run of a fixed main, a whole night's or release's run (`kind == "release"`), `test override fresh` (and
    /// its retries), and an explicit `--keep-going` custom request.
    fn always_go_on(r: &Value) -> bool {
        crate::plan::fixed::is(r)
            || (r["kind"] == "release"
                && matches!(r["purpose"].as_str(), Some("nightly" | "release")))
            || r["replaces"].is_string()
            || r["asked"]["request"]["body"]["keep_going"] == true
    }
    /// The failure policy source for `r`.
    fn after_failure(&self, r: &Value) -> driver::FailureSource {
        if Self::always_go_on(r) {
            driver::FailureSource::fixed(crate::config::AfterFailure::GoOn, 0)
        } else {
            let followed = self.followed.clone();
            driver::FailureSource::live(move || followed.read().after_failure_policy())
        }
    }
    /// Usual step durations for `recipe` on this host, scaled by `times`.
    fn step_usual_ms(
        &self,
        r: &Value,
        recipe: &Recipe,
        build_only: &BTreeSet<String>,
        times: u32,
    ) -> BTreeMap<String, u64> {
        self.step_times
            .lock()
            .unwrap()
            .for_recipe(r, recipe, build_only, times)
    }
    pub(crate) fn rustup_check(&self) -> hgl_ai_kit::Check {
        self.figures().rustup_check(|name| std::env::var(name).ok())
    }
    /// Apple's compiler for the steps, on a Mac.
    #[cfg(unix)]
    pub(crate) fn apple_check(&self) -> Option<hgl_ai_kit::Check> {
        self.apple.check()
    }
    /// After how long the hub gives a request again that a standby returned.
    pub(crate) fn standby_return(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.figures().standby_return_seconds.into())
    }
    pub(crate) fn artifact_wait(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.figures().artifact_wait_seconds.into())
    }
    pub(crate) fn check_compiled_event(&self, m: &hgl_ai_kit::Message) -> Result<()> {
        let errors = self
            .contracts
            .lock()
            .unwrap()
            .check("evt.builder.built.v3", &m.to_json());
        ensure!(errors.is_empty(), "{}", errors.join(", "));
        check_artifacts_total(&m.body)?;
        Ok(())
    }
    /// What the builder's contract has against `record`.
    fn build_errors(&self, record: &Value) -> Vec<String> {
        let schema = if record["purpose"] == crate::plan::fixed::KIND {
            MAIN_CONTRACT
        } else if record.get("reservation_ended").is_some()
            || record["gate"].is_object()
            || record["compile_only"].get("keep").is_some()
        {
            "doc.builder.build.v4"
        } else {
            BUILD_CONTRACT
        };
        self.contracts.lock().unwrap().check(schema, record)
    }
    /// Another unit wrote this document. Nothing in it selects, names or
    /// judges a run until the whole of it fits the builder's contract. The
    /// answer is what is wrong with it.
    pub fn judge_build(&self, name: &str, record: &Value) -> Option<String> {
        let mut errors = self.build_errors(record);
        // A place in the document looks like a path of this host.
        for e in &mut errors {
            let place = e.split(": ").next().unwrap_or_default();
            if place.len() > 1 && record.pointer(place).is_some() {
                e.insert_str(0, "document");
            }
        }
        if !errors.is_empty() {
            let why = errors.join(", ");
            let why = crate::redact::single_line(&why, crate::client::summary::HUB_MESSAGE);
            return Some(format!("invalid build document: {why}"));
        }
        let named = || {
            let id = field(record, "id")?;
            check_build_id(id)?;
            ensure!(
                name.strip_prefix(BUILDS) == Some(id),
                "build document names another build"
            );
            check_artifacts_total(record)?;
            if record["purpose"] == crate::plan::fixed::KIND {
                crate::plan::fixed::check_record(record)?;
            }
            Ok(())
        };
        named().err().map(|e| e.to_string())
    }
    pub fn check_build(&self, name: &str, record: &Value) -> Result<()> {
        match self.judge_build(name, record) {
            None => Ok(()),
            Some(why) => bail!(why),
        }
    }
    fn check_jobs(&self, recipe: &Recipe) -> Result<()> {
        let platform = crate::build::Platform::current().context("unknown tester platform")?;
        self.in_force_now()
            .rules
            .check_recipe(
                recipe,
                platform,
                std::env::consts::ARCH,
                self.followed.processors,
            )
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }

    /// A build's own test recipe alone, without the pack around it.
    pub async fn recipe(&self, h: &dyn Hub, b: &Value) -> Result<Recipe> {
        Ok(self.read_recipe(h, b, false, true).await?.recipe)
    }
    /// Read the packed recipe using the same placement constraint as execution.
    pub(crate) async fn timing_recipe(
        &self,
        h: &dyn Hub,
        r: &Value,
        b: &Value,
    ) -> Result<(Recipe, u64)> {
        let packed = self
            .read_recipe(h, b, crate::plan::placed_ready(r, b), true)
            .await?;
        Ok((packed.recipe, packed.revision))
    }

    /// A Ready release may leave every step for the train without a recorded plan.
    pub(crate) async fn needs_ready_recipe(
        &self,
        h: &dyn Hub,
        r: &Value,
        b: &Value,
    ) -> Result<bool> {
        if r["kind"] != "release"
            || r["purpose"] != "ready"
            || crate::plan::test_plan(r, b).is_some()
        {
            return Ok(false);
        }
        let mut pieces = Pieces {
            local_only: crate::plan::placed_ready(r, b),
            ..Pieces::of(h, self, b)
        };
        pieces.offers_recipe(None).await
    }

    /// Verify a release selection without fetching the rest of the pack.
    pub(crate) async fn release_recipe(
        &self,
        h: &dyn Hub,
        r: &Value,
        b: &Value,
        check_ready: bool,
    ) -> Result<ReleaseRecipe> {
        if crate::plan::fixed::is(r) {
            return self.main_recipe(h, r, b).await;
        }
        if r["kind"] != "release" {
            return Ok(ReleaseRecipe::Unchecked);
        }
        let opts = run_scope(r, b, crate::plan::selectors(r)?)?;
        if opts.only.is_some()
            || match &opts.plan {
                Some(rows) => rows.iter().any(|row| {
                    row.trigger_skip.is_none()
                        && row.selection != Some(crate::build::StepSelection::Unrelated)
                }),
                None => !check_ready,
            }
        {
            return Ok(ReleaseRecipe::Unchecked);
        }
        let packed = self
            .read_recipe(h, b, crate::plan::placed_ready(r, b), false)
            .await?;
        let recipe = &packed.recipe;
        check_run_recipe(recipe, r)?;
        self.check_jobs(recipe)?;
        crate::plan::check_pack(r, b, recipe, packed.revision, &opts)?;
        let platform = crate::build::Platform::current().context("unknown tester platform")?;
        let planned = driver::plan(recipe, platform, &opts)?;
        if planned.rows.iter().all(|(_, how)| how.is_skipped()) {
            let steps = skipped_rows(&planned, &opts);
            Ok(ReleaseRecipe::Empty(steps, Some(packed.revision)))
        } else {
            Ok(ReleaseRecipe::Runnable(Box::new(packed)))
        }
    }

    /// The rows of a fixed main whose plan runs no step. Its recipe has to say the same,
    /// and a build without tests can have none. `drive` checks a plan that runs one.
    async fn main_recipe(&self, h: &dyn Hub, r: &Value, b: &Value) -> Result<ReleaseRecipe> {
        let opts = run_scope(r, b, None)?;
        let rows = opts.main.as_deref().unwrap_or_default();
        if rows.iter().any(driver::fixed::Row::planned) {
            return Ok(ReleaseRecipe::Unchecked);
        }
        if rows.is_empty() {
            let mut revision = None;
            let mut pieces = Pieces::of(h, self, b);
            if pieces.offers_recipe(None).await? {
                let (text, ..) = pieces.read_tests(Some(true)).await?;
                let recipe = Recipe::parse_empty(std::str::from_utf8(&text)?)
                    .context("the handoff has no test step, and tests.toml does not say so")?;
                check_run_recipe(&recipe, r)?;
                revision = Some(digest(&text));
            }
            return Ok(ReleaseRecipe::Empty(Vec::new(), revision));
        }
        let packed = self.read_recipe(h, b, false, false).await?;
        check_run_recipe(&packed.recipe, r)?;
        let platform = crate::build::Platform::current().context("unknown tester platform")?;
        let planned = driver::plan(&packed.recipe, platform, &opts)?;
        let steps = skipped_rows(&planned, &opts);
        Ok(ReleaseRecipe::Empty(steps, Some(packed.revision)))
    }

    async fn read_recipe(
        &self,
        h: &dyn Hub,
        b: &Value,
        local_only: bool,
        once: bool,
    ) -> Result<PackedRecipe> {
        let (bytes, mode, taken) = self.read_tests(h, b, local_only, once).await?;
        let recipe = Recipe::parse(std::str::from_utf8(&bytes)?)?;
        check_owner(&recipe, b)?;
        // Nightly selection reads metadata. Prepare validates the execution host.
        Ok(PackedRecipe {
            recipe,
            revision: digest(&bytes),
            bytes,
            mode,
            taken,
        })
    }

    /// The bytes and mode of the packed `tests.toml`, and the last piece taken.
    async fn read_tests(
        &self,
        h: &dyn Hub,
        b: &Value,
        local_only: bool,
        once: bool,
    ) -> Result<(Vec<u8>, u64, Option<String>)> {
        let mut pieces = Pieces {
            once,
            local_only,
            ..Pieces::of(h, self, b)
        };
        pieces.read_tests(None).await
    }
    pub(crate) fn check_placement(&self, r: &Value, b: &Value) -> Result<()> {
        if crate::plan::placed_ready(r, b) {
            check_ready_build(r, b)?;
            ensure!(
                r["host"] == b["host"] && b["host"] == self.cfg.host,
                "placed Ready must run on its builder"
            );
        }
        Ok(())
    }

    pub async fn build(&self, h: &dyn Hub, id: &str) -> Result<Value> {
        check_build_id(id)?;
        let doc = h
            .doc_get(&format!("{BUILDS}{id}"))
            .await?
            .context(UnknownBuild)?;
        self.check_build(&doc.name, &doc.value)?;
        ensure!(doc.value["status"] == "pass", "build did not pass");
        Ok(doc.value)
    }
    /// Refuse a build whose work is replaced: its own, or that of the build it reuses. That
    /// one must be of the same unit and platform too, as `b` alone says whose work it is.
    pub(crate) async fn in_force(&self, h: &dyn Hub, b: &Value) -> Result<()> {
        if let Some(why) = replaced(b) {
            bail!(why);
        }
        let Some(from) = b["reused"]["from"].as_str() else {
            return Ok(());
        };
        let maker = self.build(h, from).await?;
        if b["gate"].is_object() {
            ensure!(
                maker["tree"] == b["tree"]
                    && maker["host"] == b["reused"]["host"]
                    && maker["reused"].is_null(),
                "different kept pack producer"
            );
            let mut maker_pieces = Pieces::of(h, self, &maker);
            let maker_inv = maker_pieces.inventory(None).await?;
            let mut build_pieces = Pieces {
                taken: maker_pieces.taken.take(),
                ..Pieces::of(h, self, b)
            };
            let build_inv = build_pieces.inventory(None).await?;
            ensure!(maker_inv == build_inv, "different kept pack producer");
        }
        if b["ready_placement"].is_string() {
            ensure!(
                maker["host"] == b["host"] && artifact_host(&maker)? == field(b, "host")?,
                "placed Ready reuses a remote build"
            );
        }
        ensure!(
            ["repo", "unit", "platform", "arch"]
                .iter()
                .all(|k| maker[k] == b[k]),
            "build reuses the work of another unit or platform"
        );
        // A gate has no version, and an artifact can state its work.
        ensure!(
            maker["version"].is_null()
                || b["version"].is_null()
                || maker["version"] == b["version"],
            "build reuses the work of another version"
        );
        match source_replaced(b, &maker) {
            Some(why) => bail!(why),
            None => Ok(()),
        }
    }
    /// The build under test of the run `r`, where that is not the one with its tests.
    async fn under_test(&self, h: &dyn Hub, r: &Value) -> Result<Option<Value>> {
        let Some(id) = r["for"].as_str() else {
            return Ok(None);
        };
        let source = self.build(h, id).await?;
        ensure!(
            source["unit"] == r["unit"] && source["repo"] == r["repo"],
            "wrong artifact under test"
        );
        self.in_force(h, &source).await?;
        Ok(Some(source))
    }
    fn task_root(&self, t: &Value) -> Result<PathBuf> {
        let repo = field(t, "repo")?;
        crate::build::check_repo(repo)?;
        let issue = t["issue"].as_u64().context("missing task")?;
        // A single component, distinct even on case-insensitive volumes.
        Ok(self
            .cfg
            .root
            .join(format!("task-{}-{issue}", hex::encode(repo))))
    }
    pub fn take(&self, r: &Value) -> Result<PathBuf> {
        let id = field(r, "id")?;
        check_build_id(id)?;
        let root = if let Some(t) = task(r) {
            self.task_root(&t)?
        } else {
            self.cfg.root.join("logs")
        };
        let making = self.task_dirs.lock().unwrap();
        #[cfg(windows)]
        let _pin = hgl_ai_kit::windows::Directory::open(&root, true)?;
        #[cfg(unix)]
        fs::create_dir_all(&root)?;
        ensure!(
            root.symlink_metadata()?.is_dir(),
            "invalid output directory"
        );
        #[cfg(windows)]
        let dir = _pin.path().join(id);
        #[cfg(unix)]
        let dir = root.canonicalize()?.join(id);
        // A run can return to this host. Keep each attempt separate, even
        // when a crash left a complete result under the same run id.
        let generation = r["claims"].as_array().map_or(0, Vec::len);
        let dir = if generation == 0 {
            dir
        } else {
            fs::create_dir_all(&dir)?;
            ensure!(dir.symlink_metadata()?.is_dir(), "invalid run directory");
            dir.join(format!("claim-{generation}"))
        };
        fs::create_dir(&dir)?;
        drop(making);
        let index = self.cfg.root.join("index");
        #[cfg(windows)]
        let _index = hgl_ai_kit::windows::Directory::open(&index, true)?;
        #[cfg(unix)]
        fs::create_dir_all(&index)?;
        // A recovering owner must see either a complete directory name or
        // no index. The run record already identifies the task.
        let mut tmp = tempfile::NamedTempFile::new_in(&index)?;
        serde_json::to_writer(&mut tmp, &dir)?;
        tmp.persist(index.join(id))?;
        Ok(dir)
    }
    fn indexed(&self, id: &str) -> Result<Option<PathBuf>> {
        check_build_id(id)?;
        let bytes = match fs::read(self.cfg.root.join("index").join(id)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let dir: PathBuf = match serde_json::from_slice(&bytes) {
            // A host that lost power can leave the name without its data.
            Err(e) if e.is_eof() => return Ok(None),
            Err(e) => bail!("unreadable run index: {}", place(&e)),
            Ok(dir) => dir,
        };
        let attempt = dir
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix("claim-"))
            .is_some_and(|n| n.parse::<usize>().is_ok());
        let run = if attempt {
            dir.parent()
        } else {
            Some(dir.as_path())
        };
        ensure!(
            run.and_then(Path::file_name) == Some(id.as_ref()),
            "invalid run directory"
        );
        Ok(Some(dir))
    }
    pub(crate) fn attempt_dir(&self, r: &Value) -> Result<Option<PathBuf>> {
        let id = field(r, "id")?;
        let generation = r["claims"].as_array().map_or(0, Vec::len);
        let mut suffix = PathBuf::from(id);
        if generation != 0 {
            suffix.push(format!("claim-{generation}"));
        }
        Ok(self.indexed(id)?.filter(|dir| dir.ends_with(suffix)))
    }
    pub fn saved_result(&self, r: &Value) -> Result<Option<crate::build::Summary>> {
        if r["taking"] != true || r["status"] != "running" {
            return Ok(None);
        }
        let id = field(r, "id")?;
        let Some(dir) = self.attempt_dir(r)? else {
            return Ok(None);
        };
        let bytes = match fs::read(dir.join(crate::store::SUMMARY_FILE)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        // A host that lost power can leave the name without its data.
        let s: crate::build::Summary = match serde_json::from_slice(&bytes) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(%id, e = %place(&e), "unreadable saved result");
                return Ok(None);
            }
        };
        ensure!(
            s.id == id
                && s.status.is_final()
                && s.host == self.cfg.host
                && s.repo == field(r, "repo")?
                && s.head.as_deref() == r["head"].as_str()
                && s.base_sha.as_deref() == r["base_sha"].as_str()
                && s.recipe_rev == r["recipe_rev"].as_u64(),
            "saved result does not match run"
        );
        Ok(Some(s))
    }
    pub fn has_output(&self, id: &str) -> Result<bool> {
        Ok(match self.indexed(id)? {
            Some(dir) => dir.try_exists()?,
            None => false,
        })
    }
    pub fn log(&self, r: &Value, body: &Value) -> Result<Vec<u8>> {
        let id = field(r, "id")?;
        let dir = self.attempt_dir(r)?.context("missing run directory")?;
        let (host, step) = (&self.cfg.host, body["step"].as_str());
        crate::log::saved_redacted(&dir, id, host, step, body["bytes"].as_str())
    }
    /// Keep `why`, which refuses the named tests of `r`, as the one log of the run, with a
    /// name on each line. Its length is returned.
    pub(crate) fn keep_refusal(&self, r: &Value, why: &str) -> Result<usize> {
        const STEP: &str = "refusal";
        let dir = self.attempt_dir(r)?.context("missing run directory")?;
        let text = why
            .replace("; ", "\n")
            .replace(": ", ":\n")
            .replace(", ", "\n")
            + "\n";
        let path = dir.join(format!("{STEP}.log"));
        fs::write(&path, &text)?;
        let mut row = crate::build::StepSummary::new(STEP, crate::build::StepStatus::NotRun);
        row.log = Some(path.display().to_string());
        row.log_bytes = text.len() as u64;
        let status = json!({"v":r["v"],"id":r["id"],"repo":r["repo"],"host":self.cfg.host,
            "platform":r["platform"],"executor":"local","status":"not-run",
            "started_at":r["started_at"],"log_dir":dir.display().to_string(),"steps":[row]});
        // The result itself has no such step, so only what finds a log names it.
        crate::store::write_status(&dir, &serde_json::from_value(status)?)?;
        Ok(text.len())
    }
    pub(crate) fn attach_failure_logs(&self, r: &Value, body: &mut Value) {
        if let Ok(Some(dir)) = self.attempt_dir(r)
            && let Ok(id) = field(r, "id")
        {
            crate::log::attach_failure_logs(&dir, id, &self.cfg.host, &self.figures().failed, body);
        }
    }
    pub fn remove(&self, t: &Value, ids: &[String]) -> Result<()> {
        // Derive deletion targets from the task and the run records,
        // never the index. A stop can come before the index is written.
        for id in ids {
            check_build_id(id)?;
        }
        // The task can be open again by now, with output of new runs (hgl-ai#4642).
        let root = self.task_root(t)?;
        cleanup::runs(&root, ids)?;
        {
            let _making = self.task_dirs.lock().unwrap();
            if let Err(e) = fs::remove_dir(&root)
                && !matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                )
            {
                return Err(e.into());
            }
        }
        let index = self.cfg.root.join("index");
        if !index.try_exists()? {
            return Ok(());
        }
        ensure!(index.symlink_metadata()?.is_dir(), "invalid run index");
        for id in ids {
            for path in [index.join(id), index.join(format!("{id}.return"))] {
                if let Err(e) = fs::remove_file(path)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(e.into());
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn prepare(
        &self,
        h: &dyn Hub,
        r: &Value,
        dir: PathBuf,
        cancel: &Cancel,
        progress: tokio::sync::watch::Sender<Value>,
        checked: Option<(&Value, PackedRecipe)>,
    ) -> Result<Prepared> {
        let b = self.build(h, field(r, "build")?).await?;
        ensure!(
            b["unit"] == r["unit"]
                && b["repo"] == r["repo"]
                && b["head"] == r["head"]
                && b["base_sha"] == r["base_sha"]
                && b["host"] == r["builder"],
            "build changed"
        );
        // The steps and the result follow this read, not the one before admission.
        // So what that one was held to holds for this one, before anything is fetched.
        check_version(r, &b)?;
        self.check_placement(r, &b)?;
        crate::asker::check_build(r, &b)?;
        crate::plan::same_plan(r, &b)?;
        crate::plan::check_plan(r, &b)?;
        self.in_force(h, &b).await?;
        // If the builder record changed while we waited, use its current pack.
        let recipe = checked
            .filter(|(before, _)| **before == b)
            .map(|(_, recipe)| recipe);
        self.prepare_pack(h, r, (&b, recipe), dir, cancel, progress)
            .await
    }

    pub(crate) async fn prepare_pack(
        &self,
        h: &dyn Hub,
        r: &Value,
        (b, mut recipe): (&Value, Option<PackedRecipe>),
        dir: PathBuf,
        cancel: &Cancel,
        progress: tokio::sync::watch::Sender<Value>,
    ) -> Result<Prepared> {
        let id = field(r, "id")?;
        let diagnostic = r["kind"] == "programs";
        let under_test = if diagnostic {
            None
        } else {
            self.under_test(h, r).await?
        };
        let place = self.place(id)?;
        let base = place.as_ref().map_or(&dir, |place| &place.dir);
        #[cfg(windows)]
        let _pin = hgl_ai_kit::windows::Directory::open(base, false)?;
        let root = base.join("work");
        let tmp = base.join("scratch");
        let out = base.join("output");
        let mut inputs = BTreeMap::new();
        let named = match diagnostic {
            true => None,
            false => crate::plan::selectors(r)?,
        };
        let pieces = Pieces {
            taken: recipe.as_mut().and_then(|recipe| recipe.taken.take()),
            recipe,
            local_only: crate::plan::placed_ready(r, b),
            check: named.map(|names| -> RecipeCheck<'_> {
                Box::new(move |path, listed| check_named(r, listed, &names, path))
            }),
            ..Pieces::of(h, self, b)
        };
        let pack_left = if diagnostic {
            self.program_pack(pieces, &root, &mut inputs, cancel, &progress)
                .await?
        } else {
            fetch(pieces, &root, &mut inputs, cancel, &progress).await?
        };
        let pack = root.join("artifacts/pack");
        // Keep the step's pack path for notes published after scratch cleanup or restart.
        if place.is_some()
            && pack.to_str().is_some()
            && let Err(e) = fs::write(
                dir.join(crate::log::CHECKOUT_FILE),
                crate::exec::step_path(&pack),
            )
        {
            tracing::warn!(%id, kind = ?e.kind(), "could not save test pack path");
        }
        #[cfg(windows)]
        let pack_pin = hgl_ai_kit::windows::Directory::open(&pack, false)?;
        let mut env = vec![
            ("HGL_AI_BUILD_ID".into(), field(r, "build")?.to_owned()),
            ("HGL_AI_RUN_ID".into(), id.into()),
        ];
        let remaining = if let Some(source) = &under_test {
            let under = pack.join("under-test");
            fs::create_dir(&under)?;
            let left = fetch(
                Pieces::of(h, self, source),
                &under,
                &mut inputs,
                cancel,
                &progress,
            )
            .await?;
            env.push((
                "HGL_AI_UNDER_TEST".into(),
                crate::exec::step_path(&under.join("artifacts")),
            ));
            left
        } else {
            pack_left
        };
        #[cfg(windows)]
        let _ = remaining;
        // Packed entry points run from the unpacked unit. Preserve the
        // declared paths of additional outputs alongside tests/ and bin/.
        let artifacts = pack.join("artifacts");
        fs::create_dir(&artifacts)?;
        #[cfg(windows)]
        let _outputs = hgl_ai_kit::windows::Directory::open(&artifacts, false)?;
        for entry in fs::read_dir(root.join("artifacts"))? {
            let entry = entry?;
            if entry.file_name() != "pack" {
                let target = artifacts.join(entry.file_name());
                fs::rename(entry.path(), &target)?;
                inputs = inputs
                    .into_iter()
                    .map(|(k, v)| {
                        let p = k
                            .strip_prefix(entry.path())
                            .map_or_else(|_| k.clone(), |rel| target.join(rel));
                        (p, v)
                    })
                    .collect();
            }
        }
        #[cfg(windows)]
        let _recipe = pack_pin.read("tests.toml")?;
        // Some compile-only packs contain just tests/ entry points.
        // An advertised recipe must always parse and own this build.
        let manifest = pack.join("tests.toml");
        let (text, mut recipe) =
            if diagnostic && !inputs.contains_key(&manifest) && !manifest.try_exists()? {
                (
                    String::new(),
                    serde_json::from_value(json!({"repo":b["repo"],"unit":b["unit"],"step":[]}))?,
                )
            } else {
                let text = crate::recipe::read(&manifest).context("unusable packed tests.toml")?;
                let recipe = Recipe::parse(&text)?;
                (text, recipe)
            };
        check_run_recipe(&recipe, r)?;
        let mut program_ids = BTreeMap::new();
        let only = if diagnostic {
            let names: Vec<String> = serde_json::from_value(r["programs"].clone())?;
            Some(programs::select(
                &mut recipe,
                &pack,
                &names,
                &mut program_ids,
            )?)
        } else {
            crate::plan::selectors(r)?
        };
        if diagnostic && let Some(selected) = &only {
            recipe.steps.retain(|s| selected.contains(&s.name));
        }
        self.check_jobs(&recipe)?;
        let build_only = match &only {
            None => BTreeSet::new(),
            Some(names) => add_packed(&mut recipe, names, |file| {
                pack.join("tests").join(file).is_file()
            })?,
        };
        if self.admission.is_none() {
            self.in_force_now()
                .rules
                .set_jobs(
                    &mut recipe,
                    crate::build::Platform::current().context("unknown tester platform")?,
                    std::env::consts::ARCH,
                    self.followed.processors,
                )
                .map_err(anyhow::Error::msg)?;
        }
        let figures = self.figures();
        let (taken, rustup_home) = figures.taken_over(|name| std::env::var(name).ok());
        // The last value of a name counts: the tester's and the recipe's come after these.
        env = taken.into_iter().chain(env).collect();
        fs::create_dir(&tmp)?;
        fs::create_dir(&out)?;
        let ws = Workspace::of(&pack, &out, &tmp);
        env.push(("HGL_AI_BUILD_DIR".into(), ws.build.clone()));
        let meta = driver::Meta {
            id: id.into(),
            host: self.cfg.host.clone(),
            repo: recipe.repo.clone(),
            head: b["head"].as_str().map(String::from),
            base_sha: b["base_sha"].as_str().map(String::from),
            recipe_rev: Some(digest(text.as_bytes())),
            ..Default::default()
        };
        let scope = run_scope(r, b, only)?;
        let after_failure = Some(self.after_failure(r));
        let step_usual_ms = self.step_usual_ms(r, &recipe, &build_only, scope.times);
        let opts = driver::Options {
            resume: crate::plan::resume::load(h, r, digest(text.as_bytes())).await?,
            program_ids: diagnostic.then_some(program_ids),
            admission: self.admission.as_ref().map(|h| {
                h.build()
                    .for_gate(landing(r))
                    .last(crate::plan::fixed::is(r))
            }),
            measured_as: peaks::scope(r),
            keep_going: crate::plan::fixed::is(r)
                || r["kind"] == "release"
                || r["asked"]["request"]["body"]["keep_going"] == true,
            after_failure,
            step_usual_ms,
            step_times: (!diagnostic).then(|| self.step_times.clone()),
            time_scope: driver::times::scope(r),
            env,
            artifact_limit: figures.step_artifacts(),
            run: field(r, "id")?.to_owned(),
            failed: figures.failed,
            log_dir: dir,
            ..scope
        };
        crate::plan::check_pack(r, b, &recipe, digest(text.as_bytes()), &opts)?;
        #[cfg(unix)]
        let opts = {
            let mut opts = opts;
            // A fixed main is tested in full, and uses nothing that another run left.
            opts.reuse = Some(if crate::plan::fixed::is(r) {
                reuse::Store::cold()
            } else {
                let age = figures.reuse_seconds;
                reuse::Store::new(&self.cfg.root, age, &recipe.repo, r, b)
            });
            let tested = under_test.as_ref().unwrap_or(b);
            let mut resources = Pieces {
                once: true,
                local_only: crate::plan::placed_ready(r, tested),
                ..Pieces::of(h, self, tested)
            };
            resources
                .supply(&recipe, &mut opts, cancel, &progress, remaining)
                .await;
            opts
        };
        let inputs = inputs
            .into_iter()
            .map(|(path, digest)| {
                let frozen = crate::exec::local::Input::freeze(&root, &path, digest)?;
                Ok((path, frozen))
            })
            .collect::<Result<_>>()?;
        let exec = Local {
            launcher: self.launcher.clone(),
            input_root: root,
            place,
            inputs,
            sdk: self.cfg.sdk.clone(),
            rustup_home,
            #[cfg(unix)]
            apple: self.apple.clone(),
            states: Default::default(),
        };
        Ok(Prepared {
            exec,
            ws,
            recipe,
            opts,
            meta,
        })
    }
}

/// How many passed runs outside a task keep their output.
const KEPT: usize = 100;
/// In a run's directory: its result is sent, so its output can age out.
const PUBLISHED: &str = "published";
const DIAGNOSTIC: &str = "not-run-published";

/// Whether a run outside a task has output here that cannot age out yet.
pub(crate) fn unmarked(root: &Path, id: &str) -> std::io::Result<bool> {
    if check_build_id(id).is_err() {
        return Ok(false);
    }
    let dir = root.join("logs").join(id);
    let metadata = match dir.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !metadata.is_dir() {
        return Ok(false);
    }
    for marker in [PUBLISHED, DIAGNOSTIC] {
        match dir.join(marker).symlink_metadata() {
            Ok(meta) if meta.is_file() => return Ok(false),
            Ok(_) => return Err(std::io::Error::other("invalid publication marker")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// A failed probe goes to the same per-run retry as an absent marker.
/// Only errors listing the directory require another scan.
pub(crate) fn unmarked_runs(root: &Path) -> std::io::Result<BTreeSet<String>> {
    let entries = match fs::read_dir(root.join("logs")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(e),
    };
    let mut runs = BTreeSet::new();
    for entry in entries {
        if let Ok(id) = entry?.file_name().into_string()
            && unmarked(root, &id).unwrap_or(true)
        {
            runs.insert(id);
        }
    }
    Ok(runs)
}

/// Let the output of a published pass outside a task age out.
pub(crate) fn age_out(root: &Path, id: &str) -> std::io::Result<()> {
    fs::File::create_new(root.join("logs").join(id).join(PUBLISHED))?;
    prune_logs(root, KEPT);
    Ok(())
}

/// Only for a drained shared run with no verdict. Keep its summaries,
/// step logs and output, including those of previous attempts.
pub(crate) fn retire_copy(root: &Path, id: &str) -> Result<()> {
    check_build_id(id)?;
    let dir = root.join("logs").join(id);
    let clear = |base: &Path| -> Result<()> {
        for name in ["work", "scratch"] {
            cleanup::task(&base.join(name))?;
        }
        Ok(())
    };
    clear(&dir)?;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && entry
                .file_name()
                .to_str()
                .and_then(|s| s.strip_prefix("claim-"))
                .is_some_and(|s| s.parse::<usize>().is_ok())
        {
            clear(&entry.path())?;
        }
    }
    fs::File::create_new(dir.join(DIAGNOSTIC))?;
    prune_logs(root, KEPT);
    Ok(())
}

/// Ends the name of a run's directory that is being removed.
const PRUNED: &str = ".pruned";

/// Published passes and diagnostics age out separately. The marker
/// follows the last send so interrupted runs keep their evidence on restart.
/// A stop can come between any two steps: the next prune goes on from there.
pub fn prune_logs(root: &Path, keep: usize) {
    let logs = root.join("logs");
    let Ok(rd) = fs::read_dir(&logs) else {
        return;
    };
    let is_run = |id: &str| check_build_id(id).is_ok();
    let mut dirs = Vec::new();
    let mut diagnostics = Vec::new();
    for e in rd.flatten() {
        let (name, path) = (e.file_name(), e.path());
        let Some(name) = name.to_str() else { continue };
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if is_run(name) && path.join(PUBLISHED).is_file() {
            dirs.push(path);
        } else if is_run(name) && path.join(DIAGNOSTIC).is_file() {
            diagnostics.push(path);
        } else if name.strip_suffix(PRUNED).is_some_and(is_run) {
            remove_pruned(&path);
        }
    }
    let live = Live::new(&logs);
    for mut group in [dirs, diagnostics] {
        group.sort();
        let n = group.len().saturating_sub(keep);
        for dir in &group[..n] {
            let Some(id) = dir.file_name().and_then(|id| id.to_str()) else {
                continue;
            };
            let Ok(Some(_idle)) = live.try_idle(id) else {
                continue;
            };
            let gone = |r: std::io::Result<()>| match r {
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
                Ok(()) => true,
            };
            // The next prune finds a run by its directory with the marker, so the directory
            // goes last, and under another name first: a removal cut short can take the marker
            // before the rest. Taking the lock made its file anew.
            let pruned = logs.join(format!("{id}{PRUNED}"));
            if gone(fs::remove_file(live.dir().join(id)))
                && gone(fs::remove_file(root.join("index").join(id)))
                && fs::rename(dir, &pruned).is_ok()
            {
                remove_pruned(&pruned);
            }
        }
    }
}

fn remove_pruned(dir: &Path) {
    if let Err(e) = cleanup::task(dir) {
        tracing::warn!(%e, "the output of a pruned run is left for the next prune");
    }
}

#[test]
fn nightly_release_and_fresh_runs_always_go_on_while_others_follow_the_hosts_figure() {
    use crate::config::AfterFailure;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.toml");
    fs::write(
        &path,
        format!(
            "[tester]\nhost='test-a'\nroot={:?}\nafter_failure='stop'\nafter_failure_minutes=7\n",
            dir.path()
        ),
    )
    .unwrap();
    let mut cfg: Settings = hgl_ai_kit::settings::load_from(&path, "tester").unwrap();
    cfg.host_file = Some(path);
    let lane = Lane::with_method(cfg, Method::Rlimit).unwrap();

    // Regular release-kind runs and custom requests (even on release/nightly builds without
    // `--keep-going`) follow the host's figure and live rules overrides.
    for run in [
        json!({"repo":"demo","unit":"compiler","kind":"release","purpose":"ready"}),
        json!({"repo":"demo","unit":"compiler","kind":"release","purpose":"gate"}),
        json!({"repo":"demo","unit":"compiler","kind":"release","purpose":"artifact"}),
        json!({"repo":"demo","unit":"compiler","kind":"custom","purpose":"release"}),
        json!({"repo":"demo","unit":"compiler","kind":"custom","purpose":"nightly"}),
        json!({"repo":"demo","unit":"compiler","kind":"custom","purpose":"iterate"}),
    ] {
        let source = lane.after_failure(&run);
        assert_eq!(
            source.get(),
            driver::FailurePolicy {
                mode: AfterFailure::Stop,
                minutes: 7,
            },
            "{run}"
        );
        // Live rules update reaches the source immediately.
        lane.set_step_figures(json!({"after_failure":"finish-running","after_failure_minutes":3}))
            .unwrap();
        assert_eq!(
            source.get(),
            driver::FailurePolicy {
                mode: AfterFailure::FinishRunning,
                minutes: 3,
            },
            "{run}"
        );
        lane.set_step_figures(json!({})).unwrap();
    }

    // Whole nightly/release runs, `test override fresh` (and its retry), and `--keep-going`
    // always go on.
    for run in [
        json!({"repo":"demo","unit":"compiler","kind":"release","purpose":"nightly"}),
        json!({"repo":"demo","unit":"compiler","kind":"release","purpose":"release"}),
        json!({
            "repo":"demo","unit":"compiler","kind":"release","purpose":"gate",
            "replaces":"20261226-060000-abcdef"
        }),
        json!({
            "repo":"demo","unit":"compiler","kind":"release","purpose":"ready",
            "replaces":"20261226-060000-abcdef","retry_of":"20261226-061000-abcdef"
        }),
        json!({
            "repo":"demo","unit":"compiler","kind":"custom","purpose":"gate",
            "asked":{"request":{"body":{"keep_going":true}}}
        }),
    ] {
        assert_eq!(
            lane.after_failure(&run).get().mode,
            AfterFailure::GoOn,
            "{run}"
        );
    }

    // Learned step durations from prior hub runs populate `step_usual_ms`; build-only
    // packed tests stay scoped to their own build.
    let here = Peer::here();
    let history = [
        json!({
            "id": "20261226-050000-000001",
            "host": "test-a",
            "repo": "demo",
            "unit": "compiler",
            "kind": "release",
            "purpose": "artifact",
            "build": "20261226-050000-aaaaaa",
            "platform": here.platform,
            "arch": here.arch,
            "steps": [{"name": "sdk-plain", "status": "pass", "wall_ms": 1_560_000}],
        }),
        json!({
            "id": "20261226-051000-000002",
            "host": "test-a",
            "repo": "demo",
            "unit": "compiler",
            "kind": "custom",
            "purpose": "gate",
            "build": "20261226-051000-bbbbbb",
            "platform": here.platform,
            "arch": here.arch,
            "steps": [{"name": "probe", "status": "pass", "wall_ms": 5_000}],
        }),
    ];
    lane.learn(&history);
    let recipe = Recipe::parse(
        "repo='demo'\n[[step]]\nname='sdk-plain'\nrun='a'\n\
         [[step]]\nname='probe'\nrun='tests/probe'\n[[step]]\nname='unknown'\nrun='c'\n",
    )
    .unwrap();
    let build_only = BTreeSet::from(["probe".into()]);
    let same_build = json!({
        "repo":"demo","unit":"compiler","kind":"custom","purpose":"gate",
        "build":"20261226-051000-bbbbbb"
    });
    assert_eq!(
        lane.step_usual_ms(&same_build, &recipe, &build_only, 1),
        BTreeMap::from([("probe".into(), 5_000), ("sdk-plain".into(), 1_560_000)])
    );
    let other_build = json!({
        "repo":"demo","unit":"compiler","kind":"custom","purpose":"gate",
        "build":"20261226-052000-cccccc"
    });
    assert_eq!(
        lane.step_usual_ms(&other_build, &recipe, &build_only, 1),
        BTreeMap::from([("sdk-plain".into(), 1_560_000)])
    );
}

#[test]
fn only_an_issue_on_task_work_names_a_task() {
    let of = |kind: &str, purpose: &str, about: Value| {
        task(&json!({"repo":"demo","kind":kind,"purpose":purpose,"about":about}))
    };
    let both = json!({"issue":12,"pr":34});
    let bound = Some(json!({"repo":"demo","issue":12}));
    for purpose in ["ready", "gate"] {
        assert_eq!(of("release", purpose, both.clone()), bound);
        assert_eq!(of("release", purpose, json!({"pr":12})), None);
    }
    for purpose in ["artifact", "release", "nightly"] {
        assert_eq!(of("release", purpose, both.clone()), None);
        // A role can ask for its own tests of such a build.
        assert_eq!(of("custom", purpose, both.clone()), bound);
        // The envelopes of a run follow the same rule (hgl-ai#3215).
        assert!(shared(&json!({"kind":"release","purpose":purpose})));
        assert!(!shared(&json!({"kind":"custom","purpose":purpose})));
    }
    assert!(!shared(&json!({"kind":"release","purpose":"gate"})));
    assert_eq!(of("rehearsal", "custom", both.clone()), None);
    // Without the copy the kept request names it, under the same exclusions.
    let mut r = json!({"repo":"demo","kind":"custom","purpose":"ready",
        "asked":{"request":{"env":{"about":both}}}});
    assert_eq!(task(&r), bound);
    r["taking"] = true.into();
    assert_eq!(task(&r), bound);
    r["kind"] = "release".into();
    r["purpose"] = "artifact".into();
    assert_eq!(task(&r), None);
}

/// hgl-ai#4086: an old and a new tester on one host each check with their own.
#[test]
fn a_build_is_judged_by_the_programs_own_contracts_not_by_a_named_directory() {
    let dir = tempfile::tempdir().unwrap();
    let named = dir.path().join("contracts/builder");
    fs::create_dir_all(&named).unwrap();
    // A schema that takes no record. The installer still names such a directory.
    fs::write(
        named.join(format!("{BUILD_CONTRACT}.schema.json")),
        r#"{"type":"string"}"#,
    )
    .unwrap();
    let cfg = json!({"host":"test-a","root":dir.path(),
        "contracts":dir.path().join("contracts")});
    let lane = Lane::new(serde_json::from_value(cfg).unwrap()).unwrap();
    let record: Value = serde_json::from_str(include_str!(
        "../../../contracts/builder/doc.builder.build.v2.examples/ok/gate-pass-replaced.json"
    ))
    .unwrap();
    let name = format!("{BUILDS}{}", record["id"].as_str().unwrap());
    assert_eq!(lane.judge_build(&name, &record), None);
}

#[test]
fn a_job_count_out_of_range_stops_the_start_with_and_without_a_pool() {
    let root = tempfile::tempdir().unwrap();
    let start = |resources: Value| {
        let cfg = json!({"host":"test-a","root":root.path(),
            "resources":resources});
        Lane::with_method(serde_json::from_value(cfg).unwrap(), Method::Rlimit)
    };
    for resources in [
        json!({"step_jobs":1025}),
        json!({"step_jobs":1025,"concurrency":0}),
        json!({"step_jobs":1025,"concurrency":1}),
    ] {
        let e = start(resources.clone()).err().unwrap().to_string();
        assert!(e.contains("resources.step_jobs"), "{resources}: {e}");
    }
    assert!(start(json!({"step_jobs":1})).is_ok());
}

#[test]
fn task_cleanup_is_scoped_even_with_a_missing_or_misdirected_index() {
    let root = tempfile::tempdir().unwrap();
    let lane = Lane::with_method(
        serde_json::from_value(json!({
            "host":"test-a","root":root.path()
        }))
        .unwrap(),
        Method::Rlimit,
    )
    .unwrap();
    let run = |id: &str, repo: &str, issue: u64| {
        json!({
            "id":id, "repo":repo, "about":{"issue":issue}
        })
    };
    let ids: [String; 2] = [
        "20261218-172233-9c04ee".into(),
        "20261218-172234-9c04ee".into(),
    ];
    let first = run(&ids[0], "demo", 12);
    let dir = lane.take(&first).unwrap();
    let second = lane.take(&run(&ids[1], "demo", 12)).unwrap();
    let other = lane
        .take(&run("20261218-172235-9c04ee", "demo", 13))
        .unwrap();
    let index = root.path().join("index");
    let marker = index.join(format!("{}.return", ids[0]));
    fs::rename(index.join(&ids[0]), &marker).unwrap();
    fs::write(index.join(&ids[1]), serde_json::to_vec(&other).unwrap()).unwrap();
    let task = task(&first).unwrap();
    // A run that is not named keeps its output.
    lane.remove(&task, &ids[..1]).unwrap();
    assert!(!dir.exists() && second.exists());
    assert!(!marker.exists());
    for _ in 0..2 {
        lane.remove(&task, &ids).unwrap();
        assert!(!second.exists() && !second.parent().unwrap().exists());
        assert!(other.exists());
        assert!(index.join(other.file_name().unwrap()).is_file());
    }
}

#[test]
fn prune_keeps_live_and_unpublished_runs() {
    let root = tempfile::tempdir().unwrap();
    let logs = root.path().join("logs");
    let live = Live::new(&logs);
    let id = "20261218-172233-9c04ee";
    let dir = logs.join(id);
    fs::create_dir_all(&dir).unwrap();
    prune_logs(root.path(), 0);
    assert!(dir.exists());
    let run = live.register(id, 1).unwrap();
    fs::write(dir.join("published"), b"").unwrap();
    prune_logs(root.path(), 0);
    assert!(dir.exists());
    drop(run);
    prune_logs(root.path(), 0);
    assert!(!dir.exists());
}

#[test]
fn prune_leaves_no_file_of_a_pruned_run_and_every_file_of_a_locked_one() {
    let root = tempfile::tempdir().unwrap();
    let logs = root.path().join("logs");
    let index = root.path().join("index");
    fs::create_dir_all(&index).unwrap();
    let live = Live::new(&logs);
    let id = |n: usize| format!("20261218-17223{n}-9c04ee");
    let mut held = None;
    for n in 0..5 {
        let dir = logs.join(id(n));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("published"), b"").unwrap();
        fs::write(index.join(id(n)), serde_json::to_vec(&dir).unwrap()).unwrap();
        let run = live.register(&id(n), 1).unwrap();
        if n == 1 {
            held = Some(run);
        }
    }
    let ids = |dir: &Path| -> Vec<String> {
        let names = fs::read_dir(dir).unwrap().flatten();
        let mut ids: Vec<_> = names
            .map(|e| e.file_name().into_string().unwrap())
            .filter(|n| check_build_id(n).is_ok())
            .collect();
        ids.sort();
        ids
    };
    prune_logs(root.path(), 2);
    let kept = [id(1), id(3), id(4)];
    assert_eq!(ids(&logs), kept);
    assert_eq!(ids(&index), kept);
    assert_eq!(ids(live.dir()), [id(1)]);
    drop(held);
    prune_logs(root.path(), 2);
    assert_eq!(ids(&logs), kept[1..]);
    assert_eq!(ids(&index), kept[1..]);
    assert!(ids(live.dir()).is_empty());
}

/// hgl-ai#3196: a stop between two steps of a prune left files that no later one found.
#[test]
fn a_prune_that_was_cut_short_is_finished_by_the_next() {
    let root = tempfile::tempdir().unwrap();
    let logs = root.path().join("logs");
    let live = Live::new(&logs);
    let id = "20261218-172233-9c04ee";
    let (dir, index) = (logs.join(id), root.path().join("index").join(id));
    let pruned = logs.join(format!("{id}{PRUNED}"));
    fs::create_dir_all(dir.join("artifacts")).unwrap();
    fs::write(dir.join("published"), b"").unwrap();
    fs::create_dir_all(index.parent().unwrap()).unwrap();
    fs::write(&index, b"{}").unwrap();
    let held = live.register(id, 1).unwrap();
    prune_logs(root.path(), 0);
    assert!(dir.join("published").is_file() && index.is_file());
    assert!(live.dir().join(id).is_file());
    drop(held);

    // A file in the way ends it before the directory goes: the lock file is gone by then,
    // and the marker still names the run.
    fs::write(&pruned, b"").unwrap();
    // Windows can replace a regular file on rename unless an open
    // handle denies delete sharing.
    #[cfg(windows)]
    let blocker = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::File::options()
            .read(true)
            .share_mode(0)
            .open(&pruned)
            .unwrap()
    };
    prune_logs(root.path(), 0);
    assert!(dir.join("published").is_file());
    assert!(!index.exists());
    assert!(!live.dir().join(id).exists());
    #[cfg(windows)]
    drop(blocker);
    fs::remove_file(&pruned).unwrap();
    prune_logs(root.path(), 0);
    assert!(!dir.exists() && !pruned.exists() && !live.dir().join(id).exists());

    // Cut short in the directory, after the marker went.
    fs::create_dir_all(pruned.join("artifacts")).unwrap();
    prune_logs(root.path(), 100);
    assert!(!pruned.exists());
}

/// hgl-ai#7431
#[test]
fn the_check_before_the_fetch_finds_a_program_as_the_volume_does() {
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("tests.toml");
    fs::write(
        &recipe,
        "repo='demo'\nunit='kit'\n[[step]]\nname='unit'\nrun='unit'\n",
    )
    .unwrap();
    let r = json!({"repo":"demo","unit":"kit","kind":"custom"});
    let program = if cfg!(windows) { "Suite.EXE" } else { "Suite" };
    let listed = [
        format!("artifacts/pack/tests/{program}"),
        "artifacts/pack/other".into(),
    ];
    let b = json!({"steps":[{"name":"pack","status":"pass","artifacts":listed}]});
    let resolved = inline_inventory(&b).unwrap();
    let refs: Vec<&str> = resolved.iter().map(String::as_str).collect();
    let check = |names: &[&str], any_case| {
        let names: Vec<_> = names.iter().map(|n| (*n).to_owned()).collect();
        check_listed(&r, &refs, &names, &recipe, any_case)
    };
    check(&["unit", "suite"], true).unwrap();
    // What is told is certain: a name in another spelling is a step or is refused too.
    for (any_case, wrong, here) in [
        (true, "typo, other", "unit, suite"),
        (false, "suite, typo, other", "unit"),
    ] {
        let e = check(&["suite", "typo", "other"], any_case).unwrap_err();
        assert!(e.downcast_ref::<driver::NoPlan>().unwrap().invalid);
        let e = e.to_string();
        assert!(e.contains(&format!(": no step {wrong}; steps on ")), "{e}");
        assert!(e.ends_with(&format!(": {here}")), "{e}");
    }
    // The volume itself is asked.
    fs::write(dir.path().join("Probe"), "").unwrap();
    let ignores_case = dir.path().join("probe").exists();
    let names = ["suite".to_owned()];
    let found = check_named(&r, &refs, &names, &recipe).is_ok();
    assert_eq!(found, ignores_case);
}

#[test]
fn an_unreadable_saved_result_is_told_by_its_place_only() {
    let text = r#"{"status":"password=fixture"}"#;
    let e = serde_json::from_str::<crate::build::Summary>(text).unwrap_err();
    assert!(e.to_string().contains("fixture"));
    let told = place(&e);
    assert!(told.starts_with("data error at line 1 column "), "{told}");
    assert!(!told.contains("fixture"));
}

#[cfg(test)]
mod piece_tests {
    use super::*;
    use futures::StreamExt;
    use hgl_ai_kit::hub::memory::{MemoryClient, MemoryHub};

    #[cfg(unix)]
    mod resources;

    const BUILD: &str = "20261219-110000-abcdef";
    const PATH: &str = "artifacts/build/tests.tar";

    #[test]
    fn progress_crosses_each_mib_after_a_builder_upgrade() {
        let (send, updates) = tokio::sync::watch::channel(Value::Null);
        let progress = Progress {
            send,
            file: 1,
            files: 1,
        };
        let size = CHUNK + 4 * LARGE + 7;
        let mut offset = 0;
        progress.bytes(0, size);
        progress.advance(&mut offset, CHUNK as usize, size);
        for previous in [0, CHUNK + (1 << 20)] {
            progress.advance(&mut offset, LARGE as usize, size);
            assert_eq!(updates.borrow()["bytes"], previous);
            progress.advance(&mut offset, LARGE as usize, size);
            assert_eq!(updates.borrow()["bytes"], offset);
        }
        progress.advance(&mut offset, 7, size);
        assert_eq!(updates.borrow()["bytes"], size);
    }

    #[test]
    fn each_piece_must_fill_a_negotiated_range_or_reach_the_end() {
        let part = |n: u64, size| {
            let data = STANDARD.encode(vec![1; n as usize]);
            Pieces::decode(&json!({"size":size,"mode":0o600,"data":data}), CHUNK)
        };
        for n in [CHUNK, LARGE] {
            assert!(part(n, 2 * LARGE).is_ok());
            assert!(part(n - 1, 2 * LARGE).is_err());
            assert!(part(n + 1, 2 * LARGE).is_err());
        }
        assert!(part(7, CHUNK + 7).is_ok());
        assert!(part(8, CHUNK + 7).is_err());
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_reused_file_is_private_and_a_changed_offer_restarts_at_zero() {
        use std::os::unix::fs::MetadataExt;
        let (memory, _) = MemoryHub::scripted();
        memory
            .rights(&toml::from_str(include_str!("../../../contracts/builder/hub.toml")).unwrap());
        memory.unit("tester", "tester", true);
        let h = memory.connect("tester.test-a");
        let builder = memory.connect("builder.test-a");
        let mut asks = builder.requests("builder").await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let trusted = root.path().canonicalize().unwrap().join("build");
        let cfg = json!({"host":"test-a","root":root.path().join("tester"),"builder_root":trusted});
        let lane = Lane::new(serde_json::from_value(cfg).unwrap()).unwrap();
        let build = json!({"id":"20261219-120000-abcdef","host":"test-b",
            "reused":{"from":BUILD,"host":"test-a","how":"pass"},
            "platform":std::env::consts::OS,"arch":std::env::consts::ARCH,
            "steps":[{"status":"pass","artifacts":[PATH]}]});
        let suffix = Path::new("artifacts").join(BUILD).join("build/tests.tar");
        let source = trusted.join(&suffix);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, b"local").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o751)).unwrap();
        let meta = source.metadata().unwrap();
        let offer = json!({"path":source,"mode":0o751,"size":5,"dev":meta.dev(),"ino":meta.ino()});
        // Placed Ready transfers finish with a verified file or fail closed.
        // A changed inode must not cause another request for the pack bytes.
        for valid in [true, false] {
            let mut value = offer.clone();
            if !valid {
                value["ino"] = 0.into();
            }
            let serve = async {
                let d = asks.next().await.unwrap().unwrap();
                let m = d.message.as_ref().unwrap();
                assert_eq!(m.body["local"], true);
                builder
                    .answer(m, Reply::value(value).body(&m.env.id))
                    .await
                    .unwrap();
                d.ack().await.unwrap();
                asks.next().await
            };
            let mut pieces = Pieces {
                local_only: true,
                ..Pieces::of(&h, &lane, &build)
            };
            tokio::select! {
                result = pieces.range(PATH,0,true) => {
                    if valid { assert!(matches!(result,Ok(Part::File(_)))); }
                    else { assert!(result.is_err()); }
                }
                _ = serve => panic!("unexpected remote fallback"),
            }
        }
        for (case, key) in ["ok", "size", "mode", "ino", "other root", "link"]
            .iter()
            .enumerate()
        {
            let dest = root.path().join(case.to_string());
            let mut inputs = BTreeMap::new();
            let (send, updates) = tokio::sync::watch::channel(Value::Null);
            let mut value = offer.clone();
            let want = if case == 0 { b"local" } else { b"bytes" };
            if *key == "other root" {
                // Same owner, inventory path, mode and size. All offered
                // metadata is true of the file under the wrong root.
                let other = root
                    .path()
                    .canonicalize()
                    .unwrap()
                    .join("other")
                    .join(&suffix);
                fs::create_dir_all(other.parent().unwrap()).unwrap();
                fs::write(&other, b"wrong").unwrap();
                fs::set_permissions(&other, meta.permissions()).unwrap();
                let other_meta = other.metadata().unwrap();
                value["path"] = json!(other);
                value["dev"] = other_meta.dev().into();
                value["ino"] = other_meta.ino().into();
            } else if *key == "link" {
                let moved = root.path().join("moved");
                fs::rename(&trusted, &moved).unwrap();
                std::os::unix::fs::symlink(moved, &trusted).unwrap();
            } else if case != 0 {
                value[*key] = 0.into();
            }
            let serve = async {
                let mut taken = None;
                for n in 0..=usize::from(case != 0) {
                    let d = asks.next().await.unwrap().unwrap();
                    let m = d.message.as_ref().unwrap();
                    assert_eq!(m.body["bytes"], "0-524288");
                    assert_eq!(m.body["large"], true);
                    assert_eq!(m.body["local"] == true, n == 0);
                    assert_eq!(m.body["taken"].as_str(), taken.as_deref());
                    taken = Some(m.env.id.clone());
                    let reply = if n == 0 {
                        value.clone()
                    } else {
                        json!({"size":5,"mode":0o751,"data":STANDARD.encode(want)})
                    };
                    builder
                        .answer(m, Reply::value(reply).body(&m.env.id))
                        .await
                        .unwrap();
                    d.ack().await.unwrap();
                }
                let _extra = asks.next().await;
            };
            let cancel = Cancel::default();
            tokio::select! {
                result = fetch(Pieces::of(&h, &lane, &build), &dest, &mut inputs, &cancel, &send) => { result.unwrap(); },
                () = serve => panic!("unexpected piece request for {key}"),
            }
            let target = dest.join(PATH);
            assert_eq!(inputs[&target], <[u8; 32]>::from(Sha256::digest(want)));
            assert_eq!(target.metadata().unwrap().mode() & 0o777, 0o751);
            assert_eq!(fs::read(&target).unwrap(), want);
            fs::write(target, b"changed").unwrap();
            assert_eq!(fs::read(&source).unwrap(), b"local");
            assert_eq!(
                *updates.borrow(),
                json!({"file":1,"files":1,"bytes":5,"size":5})
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_the_installed_pair_has_an_implicit_builder_root() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let mut cfg: Settings = serde_json::from_value(json!({
            "host":"test-a", "root":base.join("test")
        }))
        .unwrap();
        assert_eq!(cfg.local_builder(), None);
        cfg.host_file = Some(base.join("services/tester.toml"));
        assert_eq!(cfg.local_builder(), Some(base.join("build")));
        cfg.root = base.join("elsewhere");
        assert_eq!(cfg.local_builder(), None);
        cfg.builder_root = Some("relative".into());
        assert_eq!(cfg.local_builder(), None);
        cfg.builder_root = Some(base.join("../build"));
        assert_eq!(cfg.local_builder(), None);
    }

    async fn serve_piece(asks: &mut hgl_ai_kit::Deliveries, builder: &MemoryClient, bytes: &[u8]) {
        let d = asks.next().await.unwrap().unwrap();
        let m = d.message.clone().unwrap();
        let value = json!({"size":bytes.len(),"mode":0o644,"data":STANDARD.encode(bytes)});
        builder
            .answer(&m, Reply::value(value).body(&m.env.id))
            .await
            .unwrap();
        d.ack().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn nightly_inspection_can_skip_an_oversized_daytime_test() {
        let (memory, _) = MemoryHub::scripted();
        memory
            .rights(&toml::from_str(include_str!("../../../contracts/builder/hub.toml")).unwrap());
        let builder = memory.connect(&memory.identity_of("builder", "test-a"));
        let h = memory.connect(&memory.identity_of("tester", "test-a"));
        let dir = tempfile::tempdir().unwrap();
        let cfg = json!({"host":"test-a","root":dir.path()});
        let lane =
            Lane::with_processors(serde_json::from_value(cfg).unwrap(), Method::Rlimit, 2).unwrap();
        let build = json!({"id":BUILD,"host":"test-a","repo":"demo"});
        let mut asks = builder.requests("builder").await.unwrap();
        let serve = serve_piece(
            &mut asks,
            &builder,
            b"repo='demo'\n[[step]]\nname='day'\nrun='test'\njobs=3",
        );
        let (read, ()) = tokio::join!(lane.recipe(&h, &build), serve);
        let recipe = read.unwrap();
        assert!(!driver::has_night_tests(
            &recipe,
            crate::build::Platform::current().unwrap()
        ));
        lane.check_jobs(&recipe).unwrap();
    }

    /// A tester that reads a reused build of one file, and the builder of the work on the
    /// same host, on a scripted hub. A piece has 60 seconds and two tries.
    struct Scripted {
        memory: MemoryHub,
        clock: hgl_ai_kit::ScriptedClock,
        builder: MemoryClient,
        h: MemoryClient,
        lane: Lane,
        build: Value,
        asks: hgl_ai_kit::Deliveries,
        dir: tempfile::TempDir,
    }

    impl Scripted {
        async fn new() -> Self {
            let (memory, clock) = MemoryHub::scripted();
            let layout = include_str!("../../../contracts/builder/hub.toml");
            memory.rights(&toml::from_str(layout).unwrap());
            memory.unit("tester", "tester", true);
            let builder = memory.connect(&memory.identity_of("builder", "test-a"));
            let h = memory.connect(&memory.identity_of("tester", "test-a"));
            let dir = tempfile::tempdir().unwrap();
            let cfg = json!({"host":"test-a","root":dir.path().join("tester"),
                "builder_root":cfg!(windows).then(|| dir.path().join("build")),
                "artifact_wait_seconds":60,"artifact_tries":2});
            let lane = Lane::with_tools(
                serde_json::from_value(cfg).unwrap(),
                Method::Rlimit,
                (2, 64 << 30),
                #[cfg(unix)]
                crate::exec::apple::Host::with(Err("not looked for".into())),
            )
            .unwrap();
            // The builder of the work's host alone is given the request.
            let build = json!({"id":BUILD,"host":"test-b",
                "reused":{"from":"20261219-100000-abcdef","host":"test-a","how":"pass"},
                "platform":std::env::consts::OS,"arch":std::env::consts::ARCH,
                "steps":[{"status":"pass","artifacts":[PATH]}]});
            let asks = builder.requests("builder").await.unwrap();
            Self {
                memory,
                clock,
                builder,
                h,
                lane,
                build,
                asks,
                dir,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn empty_program_inventory_means_the_pack_is_gone() {
        let Scripted {
            h,
            lane,
            mut build,
            dir,
            ..
        } = Scripted::new().await;
        build["steps"] = json!([{"status":"pass","artifacts":[]}]);
        let (send, _) = tokio::sync::watch::channel(Value::Null);
        let result = lane
            .program_pack(
                Pieces::of(&h, &lane, &build),
                dir.path(),
                &mut BTreeMap::new(),
                &Cancel::default(),
                &send,
            )
            .await;
        assert!(result.is_err_and(|e| e.is::<MissingPack>()));
    }

    #[tokio::test(start_paused = true)]
    async fn release_during_transfer_does_not_populate_the_cache() {
        let Scripted {
            builder,
            h,
            lane,
            mut build,
            mut asks,
            dir,
            ..
        } = Scripted::new().await;
        build["compile_only"] = json!({"keep":{"until":"20261219T164000Z","stack":"stack-42"}});
        let key = format!("{BUILDS}{}", field(&build, "id").unwrap());
        let revision = builder.doc_create(&key, build.clone()).await.unwrap();
        let mut ended = build.clone();
        ended["reservation_ended"] = json!({"reason":"release"});
        let (send, _) = tokio::sync::watch::channel(Value::Null);
        let mut inputs = BTreeMap::new();
        let cancel = Cancel::default();
        let copy = lane.program_pack(
            Pieces::of(&h, &lane, &build),
            dir.path(),
            &mut inputs,
            &cancel,
            &send,
        );
        tokio::pin!(copy);
        assert!(futures::poll!(&mut copy).is_pending());
        builder.doc_update(&key, ended, revision).await.unwrap();
        let (result, ()) = tokio::join!(copy, serve_piece(&mut asks, &builder, b"pack"));
        assert!(result.unwrap_err().is::<MissingPack>());
        assert!(!dir.path().join(PATH).exists());
    }

    #[tokio::test(start_paused = true)]
    async fn kept_pack_is_transferred_once_and_each_workspace_is_private() {
        let Scripted {
            builder,
            h,
            lane,
            mut build,
            mut asks,
            dir,
            ..
        } = Scripted::new().await;
        build["compile_only"] = json!({"keep":{"until":"20261219T164000Z","stack":"stack-42"}});
        let serve = async {
            serve_piece(&mut asks, &builder, b"pack").await;
            assert!(asks.next().await.is_none(), "second transfer");
        };
        let read = async {
            let (send, _) = tokio::sync::watch::channel(Value::Null);
            for name in ["first", "second"] {
                if name == "second" {
                    build["id"] = "20261219-100000-a00102".into();
                    build["compile_only"]["keep"]["stack"] = "stack-43".into();
                }
                builder
                    .doc_create(
                        &format!("{BUILDS}{}", field(&build, "id").unwrap()),
                        build.clone(),
                    )
                    .await
                    .unwrap();
                let dest = dir.path().join(name);
                let mut inputs = BTreeMap::new();
                lane.program_pack(
                    Pieces::of(&h, &lane, &build),
                    &dest,
                    &mut inputs,
                    &Cancel::default(),
                    &send,
                )
                .await
                .unwrap();
                let file = dest.join(PATH);
                assert_eq!(fs::read(&file).unwrap(), b"pack");
                fs::write(file, b"modified").unwrap();
            }
        };
        tokio::select! { () = read => {}, () = serve => panic!("builder stopped") }
    }

    /// hgl-ai#3940
    #[tokio::test(start_paused = true)]
    async fn a_read_names_the_piece_before_it_and_waits_for_a_full_hub_and_its_builder() {
        let Scripted {
            memory,
            clock,
            builder,
            h,
            lane,
            build,
            mut asks,
            dir: _dir,
        } = Scripted::new().await;
        let mut pieces = Pieces::of(&h, &lane, &build);
        let mut ids = Vec::new();

        for (piece, silent) in [(0u64, 0), (1, 1)] {
            // The hub takes the request only at the second try.
            memory.cut("req.builder.artifact", 0);
            let played = async {
                let time = async {
                    loop {
                        tokio::task::yield_now().await;
                        clock.advance(chrono::Duration::seconds(1));
                    }
                };
                let answered = async {
                    for n in 0..=silent {
                        let d = asks.next().await.unwrap().unwrap();
                        let m = d.message.clone().unwrap();
                        assert_eq!(m.env.host.as_deref(), Some("test-a"));
                        // Unix has no trusted root here. Windows must use pieces
                        // even with a configured root on the same host.
                        assert!(m.body.get("local").is_none());
                        assert_eq!(m.body["taken"].as_str(), ids.last().map(String::as_str));
                        if n == silent {
                            let data = STANDARD.encode(vec![b'x'; CHUNK as usize]);
                            let value = json!({"size":2 * CHUNK,"mode":0o644,"data":data});
                            let reply = Reply::value(value).body(&m.env.id);
                            builder.answer(&m, reply).await.unwrap();
                            ids.push(m.env.id.clone());
                        }
                        d.ack().await.unwrap();
                    }
                };
                tokio::select! {
                    biased;
                    () = answered => {}
                    () = time => {}
                }
            };
            let (read, ()) = tokio::join!(pieces.range(PATH, piece * CHUNK, piece == 0), played);
            assert!(matches!(read.unwrap(),Part::Data(_,_,data) if data.len() as u64 == CHUNK));
        }

        // One that never answers ends the read, after the tries of the setting.
        let silent = async {
            loop {
                tokio::task::yield_now().await;
                clock.advance(chrono::Duration::seconds(1));
            }
        };
        let ended = tokio::select! {
            read = pieces.range(PATH, 0,true) => read.unwrap_err().to_string(),
            () = silent => unreachable!(),
        };
        assert!(ended.contains("asked 2 times"), "{ended}");
    }

    /// What the builder does with one request for the second piece.
    #[derive(Clone, Copy)]
    enum Play {
        Bytes,
        /// No answer reaches the hub, and the tester's wait ends.
        Lost,
        /// This refusal replaces the answer before the tester reads it.
        Replaced(&'static str),
    }

    /// Fetch a file of two pieces. The builder answers the first piece at once, and each
    /// request for the second one as `plays` says. Gives the bytes and the digest of the
    /// file if it is whole, and the requests.
    async fn fetch_two_pieces(
        once: bool,
        plays: &[Play],
    ) -> (Result<(Vec<u8>, [u8; 32])>, Vec<hgl_ai_kit::Message>) {
        let Scripted {
            memory: _memory,
            clock,
            builder,
            h,
            lane,
            build,
            mut asks,
            dir,
        } = Scripted::new().await;
        let mut asked = Vec::new();
        let serve = async {
            for play in [Play::Bytes].iter().chain(plays) {
                let d = asks.next().await.unwrap().unwrap();
                let m = d.message.clone().unwrap();
                asked.push(m.clone());
                if matches!(play, Play::Lost) {
                    d.ack().await.unwrap();
                    clock.set(m.env.until.unwrap());
                    continue;
                }
                let data = STANDARD.encode(vec![b'x'; CHUNK as usize]);
                let value = json!({"size":2 * CHUNK,"mode":0o644,"data":data});
                let reply = Reply::value(value).body(&m.env.id);
                builder.answer(&m, reply).await.unwrap();
                if let Play::Replaced(why) = play {
                    let target = m.reply_target().unwrap();
                    let reply = Reply::refused(*why).body(&m.env.id);
                    builder.replace_reply(&target, reply).await.unwrap();
                }
                d.ack().await.unwrap();
            }
            let _extra = asks.next().await;
        };
        let dest = dir.path().join("work");
        let mut inputs = BTreeMap::new();
        let (send, _updates) = tokio::sync::watch::channel(Value::Null);
        let cancel = Cancel::default();
        let pieces = Pieces {
            once,
            ..Pieces::of(&h, &lane, &build)
        };
        let fetched = tokio::select! {
            fetched = fetch(pieces, &dest, &mut inputs, &cancel, &send) => fetched,
            () = serve => panic!("a request too many"),
        };
        let target = dest.join(PATH);
        let whole = fetched.map(|_| (fs::read(&target).unwrap(), inputs[&target]));
        (whole, asked)
    }

    /// Each request after the first is for the second piece, has an ID of its own and still
    /// names the first piece as taken.
    fn check_asks(asked: &[hgl_ai_kit::Message], want: usize) {
        assert_eq!(asked.len(), want);
        let ids: BTreeSet<_> = asked.iter().map(|m| &m.env.id).collect();
        assert_eq!(ids.len(), want);
        assert!(asked[0].body.get("taken").is_none());
        for m in asked {
            assert_eq!(m.env.host.as_deref(), Some("test-a"));
        }
        for m in &asked[1..] {
            assert_eq!(m.body["bytes"], format!("{CHUNK}-{}", CHUNK + LARGE));
            assert_eq!(m.body["taken"], asked[0].env.id.as_str());
        }
    }

    fn check_whole(fetched: Result<(Vec<u8>, [u8; 32])>) {
        let (bytes, digest) = fetched.unwrap();
        let want = vec![b'x'; 2 * CHUNK as usize];
        assert!(bytes == want, "{} bytes", bytes.len());
        assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(&want)));
    }

    /// hgl-ai#6615
    #[tokio::test(start_paused = true)]
    async fn a_piece_whose_reply_is_lost_is_asked_for_again() {
        let (fetched, asked) = fetch_two_pieces(false, &[Play::Lost, Play::Bytes]).await;
        check_whole(fetched);
        check_asks(&asked, 3);
    }

    /// hgl-ai#6615
    #[tokio::test(start_paused = true)]
    async fn a_piece_that_was_gone_before_it_was_read_is_asked_for_again() {
        let plays = [Play::Replaced("gone"), Play::Bytes];
        let (fetched, asked) = fetch_two_pieces(false, &plays).await;
        check_whole(fetched);
        check_asks(&asked, 3);
    }

    /// hgl-ai#6615
    #[tokio::test(start_paused = true)]
    async fn silences_and_refusals_share_the_tries_and_the_last_reason_is_told() {
        let late = Play::Replaced("late");
        for (first, last, want) in [
            (Play::Lost, late, "unavailable: late (asked 2 times"),
            (late, Play::Lost, "did not answer (asked 2 times"),
        ] {
            let (fetched, asked) = fetch_two_pieces(false, &[first, last]).await;
            let why = fetched.unwrap_err().to_string();
            assert!(why.contains(want), "{why}");
            check_asks(&asked, 3);
        }
    }

    /// hgl-ai#6615
    #[tokio::test(start_paused = true)]
    async fn a_read_that_asks_once_ends_at_its_first_failure() {
        for (play, want) in [
            (Play::Lost, "builder did not answer"),
            (Play::Replaced("gone"), "artifact unavailable: gone"),
        ] {
            let (fetched, asked) = fetch_two_pieces(true, &[play]).await;
            let why = fetched.unwrap_err().to_string();
            assert!(why.contains(want), "{why}");
            check_asks(&asked, 2);
        }
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn fixed_main_prepare_pack_gives_opted_in_steps_a_cold_reuse_dir() {
        let Scripted {
            memory: _memory,
            builder,
            h,
            lane,
            mut build,
            mut asks,
            dir,
            ..
        } = Scripted::new().await;
        let head = "a".repeat(40);
        let recipe_text = concat!(
            "repo = 'demo'\n",
            "unit = 'kit'\n",
            "[[step]]\n",
            "name = 'suite'\n",
            "run = 'tests/check'\n",
            "env = { CACHE = '${HGL_AI_REUSE_DIR}' }\n",
        );
        // Seed the host reuse store before the fixed main run.
        let seeded_key = "a".repeat(64);
        let prod_run = json!({"kind": "release", "purpose": "artifact"});
        let prod_build = json!({
            "repo": "demo", "purpose": "artifact", "head": head, "base_sha": head
        });
        let prod = reuse::Store::new(&lane.cfg.root, 3600, "demo", &prod_run, &prod_build);
        let seed_dir = dir.path().join("seed");
        let seed_view = prod.view(seed_dir.clone(), std::time::SystemTime::UNIX_EPOCH);
        seed_view.seed(&Cancel::default()).unwrap();
        fs::create_dir(seed_dir.join(&seeded_key)).unwrap();
        fs::write(seed_dir.join(&seeded_key).join("lib"), b"prior").unwrap();
        seed_view.finish(true, &Cancel::default());

        build["repo"] = "demo".into();
        build["unit"] = "kit".into();
        build["head"] = head.clone().into();
        build["base_sha"] = head.clone().into();
        build["steps"] = json!([{
            "name": "pack",
            "status": "pass",
            "artifacts": ["artifacts/pack/tests.toml"]
        }]);
        let run = json!({
            "id": "20261231-193000-bb0001",
            "repo": "demo",
            "unit": "kit",
            "build": BUILD,
            "host": "test-a",
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "kind": "main",
            "purpose": "main",
            "main_head": head,
            "asked": {
                "event": {
                    "body": {
                        "handoff": {
                            "run": "20261231-193000-bb0001",
                            "test_plan": [{"name": "suite", "status": "planned"}]
                        }
                    }
                }
            }
        });
        let serve = async {
            while let Some(d) = asks.next().await {
                let d = d.unwrap();
                let m = d.message.as_ref().unwrap();
                let value = json!({
                    "size": recipe_text.len(),
                    "mode": 0o644,
                    "data": STANDARD.encode(recipe_text.as_bytes()),
                });
                builder
                    .answer(m, Reply::value(value).body(&m.env.id))
                    .await
                    .unwrap();
                d.ack().await.unwrap();
            }
        };
        let (send, _) = tokio::sync::watch::channel(Value::Null);
        let cancel = Cancel::default();
        let out = dir.path().join("run");
        fs::create_dir_all(&out).unwrap();
        let prepared = tokio::select! {
            prepared = lane.prepare_pack(&h, &run, (&build, None), out, &cancel, send) => prepared.unwrap(),
            () = serve => panic!("builder stream closed"),
        };
        let store = prepared
            .opts
            .reuse
            .as_ref()
            .expect("fixed main must still provide a cold reuse store");
        // Verify seeding gives a private empty dir without reading, sweeping, or publishing.
        let attempt_dir = dir.path().join("attempt-reuse");
        let view = store.view(attempt_dir.clone(), std::time::SystemTime::UNIX_EPOCH);
        view.seed(&cancel).unwrap();
        assert!(attempt_dir.is_dir());
        assert_eq!(fs::read_dir(&attempt_dir).unwrap().count(), 0);
        let fresh_key = "b".repeat(64);
        fs::create_dir(attempt_dir.join(&fresh_key)).unwrap();
        fs::write(attempt_dir.join(&fresh_key).join("lib"), b"main").unwrap();
        view.finish(true, &cancel);
        assert!(!attempt_dir.exists());
        // Pre-existing host entry survives and nothing from the fixed main run was published.
        let check_dir = dir.path().join("check");
        let check = prod.view(check_dir.clone(), std::time::SystemTime::UNIX_EPOCH);
        check.seed(&cancel).unwrap();
        assert!(check_dir.join(&seeded_key).join("lib").is_file());
        assert!(!check_dir.join(&fresh_key).exists());
        check.finish(false, &cancel);
    }

    #[test]
    fn artifacts_total_must_be_an_integer_strictly_greater_than_artifacts_len() {
        let bad_summary: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/summary.v1.examples/reader-bad/artifacts-total-not-greater.json"
        ))
        .unwrap();
        assert!(check_artifacts_total(&bad_summary).is_err());

        let ok_summary: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/summary.v1.examples/ok/bounded-artifacts.json"
        ))
        .unwrap();
        check_artifacts_total(&ok_summary).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let lane = Lane::with_method(
            serde_json::from_value(json!({"host":"test-a","root":dir.path()})).unwrap(),
            Method::Rlimit,
        )
        .unwrap();
        let mut record: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/doc.builder.build.v2.examples/ok/gate-pass-replaced.json"
        ))
        .unwrap();
        let name = format!("{BUILDS}{}", record["id"].as_str().unwrap());

        record["steps"] = ok_summary["steps"].clone();
        assert_eq!(lane.judge_build(&name, &record), None);

        record["steps"] = bad_summary["steps"].clone();
        assert!(lane.judge_build(&name, &record).is_some());

        // Less than length, non-integer spelling, and invalid first_attempt totals are refused.
        for bad_steps in [
            json!([{"name":"pack","status":"pass","artifacts":["a","b"],"artifacts_total":1}]),
            json!([{"name":"pack","status":"pass","artifacts":["a","b"],"artifacts_total":3.0}]),
            json!([{"name":"pack","status":"fail","artifacts":["a"],"artifacts_total":1}]),
            json!([{"name":"pack","status":"pass","artifacts":[],"artifacts_total":0}]),
            json!([{
                "name":"pack","status":"pass","artifacts":["a"],
                "first_attempt":{
                    "exit":1,"wall_ms":10,"log_bytes":10,"errors":1,"warnings":0,
                    "artifacts":["artifacts/pack@first/a"],"artifacts_total":1
                }
            }]),
            json!([{
                "name":"pack","status":"pass","artifacts":["a"],
                "first_attempt":{
                    "exit":1,"wall_ms":10,"log_bytes":10,"errors":1,"warnings":0,
                    "artifacts":["artifacts/pack@first/a"],"artifacts_total":2.0
                }
            }]),
        ] {
            record["steps"] = bad_steps.clone();
            assert!(
                lane.judge_build(&name, &record).is_some(),
                "expected refusal for {bad_steps}"
            );
        }

        // Omitted artifacts has length 0, so artifacts_total >= 1 is valid.
        record["steps"] = json!([{"name":"pack","status":"pass","artifacts_total":1}]);
        assert_eq!(lane.judge_build(&name, &record), None);

        // Compiled built events enforce the same rule.
        let mut compiled: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/evt.builder.built.v3.examples/ok/compiled-kept.json"
        ))
        .unwrap();
        compiled["body"]["steps"] = bad_summary["steps"].clone();
        let msg = crate::examples::message(&compiled);
        assert!(lane.check_compiled_event(&msg).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn uncut_record_reads_steps_directly_without_fetching_inventory() {
        let Scripted {
            builder,
            h,
            lane,
            mut build,
            mut asks,
            dir,
            ..
        } = Scripted::new().await;
        let recipe_text = "repo='demo'\nunit='kit'\n[[step]]\nname='unit'\nrun='tests/unit'\n";
        let program_path = if cfg!(windows) {
            "artifacts/pack/tests/suite.exe"
        } else {
            "artifacts/pack/tests/suite"
        };
        build["repo"] = "demo".into();
        build["unit"] = "kit".into();
        // A cut first_attempt alone does not mean the passed step's own list is cut.
        build["steps"] = json!([
            {
                "name": "pack",
                "status": "pass",
                "first_attempt": {
                    "exit": 1,
                    "wall_ms": 10,
                    "log_bytes": 10,
                    "errors": 1,
                    "warnings": 0,
                    "artifacts": ["artifacts/pack@first/partial"],
                    "artifacts_total": 2
                },
                "artifacts": [
                    TESTS,
                    program_path,
                    "artifacts/@resource/lib/plain.tar"
                ]
            }
        ]);
        let files: BTreeMap<&str, &[u8]> = BTreeMap::from([
            (TESTS, recipe_text.as_bytes()),
            (program_path, b"suite-bin".as_slice()),
        ]);
        let serve = async {
            while let Some(d) = asks.next().await {
                let d = d.unwrap();
                let m = d.message.as_ref().unwrap();
                let step = m.body["step"].as_str().unwrap();
                assert_ne!(step, INVENTORY, "uncut build must not fetch {INVENTORY}");
                let bytes = files[step];
                let value = json!({
                    "size": bytes.len(),
                    "mode": 0o644,
                    "data": STANDARD.encode(bytes),
                });
                builder
                    .answer(m, Reply::value(value).body(&m.env.id))
                    .await
                    .unwrap();
                d.ack().await.unwrap();
            }
        };
        let test = async {
            let ready = json!({"kind": "release", "purpose": "ready"});
            assert!(lane.needs_ready_recipe(&h, &ready, &build).await.unwrap());
            let (read_text, _, _) = lane.read_tests(&h, &build, false, false).await.unwrap();
            assert_eq!(read_text, recipe_text.as_bytes());

            let dest = dir.path().join("work");
            let mut inputs = BTreeMap::new();
            let (send, _) = tokio::sync::watch::channel(Value::Null);
            let cancel = Cancel::default();
            let run = json!({"repo": "demo", "unit": "kit", "kind": "custom"});
            let names = vec!["unit".to_owned(), "suite".to_owned()];
            let pieces = Pieces {
                check: Some(Box::new(move |path, listed| {
                    check_named(&run, listed, &names, path)
                })),
                ..Pieces::of(&h, &lane, &build)
            };
            fetch(pieces, &dest, &mut inputs, &cancel, &send)
                .await
                .unwrap();
            assert!(dest.join(TESTS).is_file());
            assert!(dest.join(program_path).is_file());
            assert!(!dest.join("artifacts/@resource/lib/plain.tar").exists());
        };
        tokio::select! {
            () = test => {}
            () = serve => panic!("builder stream closed"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cut_record_resolves_inventory_filters_excluded_and_finds_recipe_and_programs() {
        let Scripted {
            builder,
            h,
            lane,
            mut build,
            mut asks,
            dir,
            ..
        } = Scripted::new().await;
        let recipe_text = "repo='demo'\nunit='kit'\n[[step]]\nname='unit'\nrun='tests/unit'\n";
        let empty_recipe = "repo='demo'\nunit='kit'\nstep=[]\n";
        let program_path = if cfg!(windows) {
            "artifacts/pack/tests/suite.exe"
        } else {
            "artifacts/pack/tests/suite"
        };
        build["repo"] = "demo".into();
        build["unit"] = "kit".into();
        // Neither tests.toml nor tests/suite appears before the cut.
        build["steps"] = json!([
            {
                "name": "pack",
                "status": "pass",
                "artifacts": ["artifacts/pack/early"],
                "artifacts_total": 6
            }
        ]);
        let inventory_text = format!(
            "artifacts/pack/early\n\
             artifacts/pack@first/partial.tar\n\
             artifacts/@resource/lib/plain.tar\n\
             {TESTS}\n\
             {program_path}\n\
             artifacts/pack/sub@first/kept\n"
        );
        let serve_recipe = Arc::new(Mutex::new(recipe_text.to_owned()));
        let seen_steps = Arc::new(Mutex::new(Vec::<String>::new()));
        let serve = {
            let serve_recipe = serve_recipe.clone();
            let seen_steps = seen_steps.clone();
            async move {
                while let Some(d) = asks.next().await {
                    let d = d.unwrap();
                    let m = d.message.as_ref().unwrap();
                    let step = m.body["step"].as_str().unwrap().to_owned();
                    seen_steps.lock().unwrap().push(step.clone());
                    let data: Vec<u8> = match step.as_str() {
                        INVENTORY => inventory_text.as_bytes().to_vec(),
                        TESTS => serve_recipe.lock().unwrap().as_bytes().to_vec(),
                        "artifacts/pack/early" => b"early".to_vec(),
                        "artifacts/pack/sub@first/kept" => b"kept".to_vec(),
                        p if p == program_path => b"suite".to_vec(),
                        other => panic!("unexpected artifact request: {other}"),
                    };
                    let value = json!({
                        "size": data.len(),
                        "mode": 0o644,
                        "data": STANDARD.encode(&data),
                    });
                    builder
                        .answer(m, Reply::value(value).body(&m.env.id))
                        .await
                        .unwrap();
                    d.ack().await.unwrap();
                }
            }
        };
        let test = async {
            // needs_ready_recipe discovers tests.toml beyond the cut.
            let ready = json!({"kind": "release", "purpose": "ready"});
            assert!(lane.needs_ready_recipe(&h, &ready, &build).await.unwrap());

            // read_tests resolves offers_recipe via @artifacts.txt and reads tests.toml.
            let (read_text, _, _) = lane.read_tests(&h, &build, false, false).await.unwrap();
            assert_eq!(read_text, recipe_text.as_bytes());

            // fetch resolves @artifacts.txt, checks named programs beyond the cut before the
            // rest, and excludes @first/ and @resource/.
            let dest = dir.path().join("work");
            let mut inputs = BTreeMap::new();
            let (send, _) = tokio::sync::watch::channel(Value::Null);
            let cancel = Cancel::default();
            let run = json!({"repo": "demo", "unit": "kit", "kind": "custom"});
            let names = vec!["unit".to_owned(), "suite".to_owned()];
            let before_fetch = seen_steps.lock().unwrap().len();
            let pieces = Pieces {
                check: Some(Box::new(move |path, listed| {
                    check_named(&run, listed, &names, path)
                })),
                ..Pieces::of(&h, &lane, &build)
            };
            fetch(pieces, &dest, &mut inputs, &cancel, &send)
                .await
                .unwrap();
            let fetched_order = seen_steps.lock().unwrap()[before_fetch..].to_vec();
            assert_eq!(fetched_order[0], INVENTORY);
            assert_eq!(fetched_order[1], TESTS);
            assert!(dest.join("artifacts/pack/early").is_file());
            assert!(dest.join(TESTS).is_file());
            assert!(dest.join(program_path).is_file());
            assert!(dest.join("artifacts/pack/sub@first/kept").is_file());
            assert!(!dest.join("artifacts/pack@first/partial.tar").exists());
            assert!(!dest.join("artifacts/@resource/lib/plain.tar").exists());

            // program_pack also resolves the cut inventory and skips excluded entries.
            let prog_dest = dir.path().join("programs");
            let mut prog_inputs = BTreeMap::new();
            lane.program_pack(
                Pieces::of(&h, &lane, &build),
                &prog_dest,
                &mut prog_inputs,
                &cancel,
                &send,
            )
            .await
            .unwrap();
            assert!(prog_dest.join(program_path).is_file());
            assert!(!prog_dest.join("artifacts/pack@first/partial.tar").exists());
            assert!(!prog_dest.join("artifacts/@resource/lib/plain.tar").exists());

            // main_recipe with empty plan checks @artifacts.txt once and reads tests.toml.
            *serve_recipe.lock().unwrap() = empty_recipe.to_owned();
            let before_main = seen_steps.lock().unwrap().len();
            let main_run = json!({
                "repo": "demo",
                "unit": "kit",
                "kind": "main",
                "asked": {"event": {"body": {"handoff": {"test_plan": []}}}}
            });
            let empty = lane.main_recipe(&h, &main_run, &build).await.unwrap();
            match empty {
                ReleaseRecipe::Empty(steps, rev) => {
                    assert!(steps.is_empty());
                    assert_eq!(rev, Some(digest(empty_recipe.as_bytes())));
                }
                _ => panic!("expected empty main release recipe"),
            }
            assert_eq!(
                &seen_steps.lock().unwrap()[before_main..],
                &[INVENTORY.to_owned(), TESTS.to_owned()]
            );
        };
        tokio::select! {
            () = test => {}
            () = serve => panic!("builder stream closed"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn large_cut_inventory_reads_across_byte_ranges() {
        let Scripted {
            builder,
            h,
            lane,
            mut build,
            mut asks,
            ..
        } = Scripted::new().await;
        build["steps"] = json!([{
            "name": "pack",
            "status": "pass",
            "artifacts": ["artifacts/pack/0000"],
            "artifacts_total": 10000
        }]);
        let mut lines = String::new();
        let mut count = 0usize;
        while lines.len() <= LARGE as usize {
            lines.push_str(&format!(
                "artifacts/pack/item-{count:05}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n"
            ));
            count += 1;
        }
        lines.push_str(&format!("{TESTS}\n"));
        let raw = lines.as_bytes().to_vec();
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let serve = {
            let raw = raw.clone();
            let requests = requests.clone();
            async move {
                while let Some(d) = asks.next().await {
                    let d = d.unwrap();
                    let m = d.message.as_ref().unwrap();
                    assert_eq!(m.body["step"], INVENTORY);
                    requests.lock().unwrap().push(m.body.clone());
                    let range = m.body["bytes"].as_str().unwrap();
                    let (start, end) = range.split_once('-').unwrap();
                    let start: usize = start.parse().unwrap();
                    let end: usize = end.parse::<usize>().unwrap().min(raw.len());
                    let slice = &raw[start..end];
                    let value = json!({
                        "size": raw.len(),
                        "mode": 0o644,
                        "data": STANDARD.encode(slice),
                    });
                    builder
                        .answer(m, Reply::value(value).body(&m.env.id))
                        .await
                        .unwrap();
                    d.ack().await.unwrap();
                }
            }
        };
        let mut pieces = Pieces::of(&h, &lane, &build);
        let items = tokio::select! {
            items = pieces.inventory(None) => items.unwrap(),
            () = serve => panic!("builder stream closed"),
        };
        assert_eq!(items.len(), count + 1);
        assert_eq!(items.last().map(String::as_str), Some(TESTS));
        let asked = requests.lock().unwrap();
        assert_eq!(asked.len(), 2);
        assert!(asked[0].get("taken").is_none());
        assert!(asked[1].get("taken").is_some());
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn cut_inventory_uses_verified_local_read_with_byte_range_fallback() {
        use std::os::unix::fs::MetadataExt;
        let (memory, _) = MemoryHub::scripted();
        memory
            .rights(&toml::from_str(include_str!("../../../contracts/builder/hub.toml")).unwrap());
        memory.unit("tester", "tester", true);
        let h = memory.connect("tester.test-a");
        let builder = memory.connect("builder.test-a");
        let mut asks = builder.requests("builder").await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let trusted = root.path().canonicalize().unwrap().join("build");
        let cfg = json!({"host":"test-a","root":root.path().join("tester"),"builder_root":trusted});
        let lane = Lane::new(serde_json::from_value(cfg).unwrap()).unwrap();
        let build = json!({
            "id": "20261219-120000-abcdef",
            "host": "test-a",
            "repo": "demo",
            "unit": "kit",
            "reused": {"from": BUILD, "host": "test-a", "how": "pass"},
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "steps": [{
                "name": "pack",
                "status": "pass",
                "artifacts": ["artifacts/pack/early"],
                "artifacts_total": 2
            }]
        });
        let inv_bytes = format!("artifacts/pack/early\n{TESTS}\n");
        let recipe_bytes = b"repo='demo'\nunit='kit'\n[[step]]\nname='u'\nrun='tests/u'\n";
        let inv_file = trusted.join("artifacts").join(BUILD).join("@artifacts.txt");
        let recipe_file = trusted
            .join("artifacts")
            .join(BUILD)
            .join("pack/tests.toml");
        fs::create_dir_all(recipe_file.parent().unwrap()).unwrap();
        fs::write(&inv_file, &inv_bytes).unwrap();
        fs::write(&recipe_file, recipe_bytes).unwrap();
        fs::set_permissions(&inv_file, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&recipe_file, fs::Permissions::from_mode(0o644)).unwrap();
        let inv_meta = inv_file.metadata().unwrap();
        let recipe_meta = recipe_file.metadata().unwrap();
        let inv_offer = json!({
            "path": inv_file, "mode": 0o644, "size": inv_bytes.len(),
            "dev": inv_meta.dev(), "ino": inv_meta.ino()
        });
        let recipe_offer = json!({
            "path": recipe_file, "mode": 0o644, "size": recipe_bytes.len(),
            "dev": recipe_meta.dev(), "ino": recipe_meta.ino()
        });

        // 1. Placed Ready (local_only = true) reads @artifacts.txt and tests.toml locally.
        let serve_local = async {
            for (step, offer) in [(INVENTORY, &inv_offer), (TESTS, &recipe_offer)] {
                let d = asks.next().await.unwrap().unwrap();
                let m = d.message.as_ref().unwrap();
                assert_eq!(m.body["step"], step);
                assert_eq!(m.body["local"], true);
                builder
                    .answer(m, Reply::value(offer.clone()).body(&m.env.id))
                    .await
                    .unwrap();
                d.ack().await.unwrap();
            }
            asks.next().await
        };
        tokio::select! {
            read = lane.read_tests(&h, &build, true, false) => {
                let (bytes, mode, _) = read.unwrap();
                assert_eq!(bytes, recipe_bytes);
                assert_eq!(mode, 0o644);
            }
            _ = serve_local => panic!("unexpected extra request in local_only read"),
        }

        // 2. A refused local offer for @artifacts.txt falls back to byte ranges when allowed.
        let mut bad_offer = inv_offer.clone();
        bad_offer["ino"] = 0.into();
        let serve_fallback = async {
            for n in 0..2 {
                let d = asks.next().await.unwrap().unwrap();
                let m = d.message.as_ref().unwrap();
                assert_eq!(m.body["step"], INVENTORY);
                assert_eq!(m.body["local"] == true, n == 0);
                let reply = if n == 0 {
                    bad_offer.clone()
                } else {
                    json!({
                        "size": inv_bytes.len(),
                        "mode": 0o644,
                        "data": STANDARD.encode(&inv_bytes),
                    })
                };
                builder
                    .answer(m, Reply::value(reply).body(&m.env.id))
                    .await
                    .unwrap();
                d.ack().await.unwrap();
            }
            asks.next().await
        };
        let mut pieces = Pieces::of(&h, &lane, &build);
        tokio::select! {
            inv = pieces.inventory(None) => {
                assert_eq!(inv.unwrap(), vec!["artifacts/pack/early", TESTS]);
            }
            _ = serve_fallback => panic!("unexpected extra request in fallback"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn in_force_compares_resolved_inventories_for_kept_gate_reuse() {
        let Scripted {
            builder,
            h,
            lane,
            mut asks,
            ..
        } = Scripted::new().await;
        let base_doc: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/doc.builder.build.v4.examples/ok/gate-accepted.json"
        ))
        .unwrap();
        let maker_id = "20261218-164110-a70101";
        let reuse_id = "20261218-164114-a70105";
        let mut maker = base_doc.clone();
        maker["id"] = maker_id.into();
        maker["host"] = "test-a".into();
        maker.as_object_mut().unwrap().remove("gate");
        maker.as_object_mut().unwrap().remove("reused");
        let mut reused = base_doc;
        reused["id"] = reuse_id.into();
        reused["host"] = "test-a".into();
        reused["reused"] = json!({"from": maker_id, "host": "test-a", "how": "pass"});

        let inv_by_id = Arc::new(Mutex::new(BTreeMap::<String, String>::new()));
        let inv_requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let serve = async {
            while let Some(d) = asks.next().await {
                let d = d.unwrap();
                let m = d.message.as_ref().unwrap();
                assert_eq!(m.body["step"], INVENTORY);
                let id = m.body["id"].as_str().unwrap().to_owned();
                inv_requests.lock().unwrap().push(id.clone());
                let text = inv_by_id.lock().unwrap()[&id].clone();
                let value = json!({
                    "size": text.len(),
                    "mode": 0o644,
                    "data": STANDARD.encode(text.as_bytes()),
                });
                builder
                    .answer(m, Reply::value(value).body(&m.env.id))
                    .await
                    .unwrap();
                d.ack().await.unwrap();
            }
        };

        let key = format!("{BUILDS}{maker_id}");
        let mut rev = builder.doc_create(&key, maker.clone()).await.unwrap();

        let test = async {
            // 1. Both uncut and matching: passes with no inventory fetch.
            maker["steps"] = json!([{"name":"pack","status":"pass","artifacts":["artifacts/pack/a","artifacts/pack/b"]}]);
            reused["steps"] = maker["steps"].clone();
            rev = builder.doc_update(&key, maker.clone(), rev).await.unwrap();
            lane.in_force(&h, &reused).await.unwrap();
            assert!(inv_requests.lock().unwrap().is_empty());

            // 2. Both cut and matching after filtering @first/ and @resource/: passes.
            maker["steps"] = json!([{"name":"pack","status":"pass","artifacts":["artifacts/pack/a"],"artifacts_total":2}]);
            reused["steps"] = maker["steps"].clone();
            rev = builder.doc_update(&key, maker.clone(), rev).await.unwrap();
            {
                let mut map = inv_by_id.lock().unwrap();
                map.insert(
                    maker_id.into(),
                    "artifacts/pack/a\nartifacts/pack@first/old\nartifacts/pack/b\n".into(),
                );
                map.insert(
                    reuse_id.into(),
                    "artifacts/pack/a\nartifacts/@resource/lib/plain.tar\nartifacts/pack/b\n"
                        .into(),
                );
            }
            lane.in_force(&h, &reused).await.unwrap();
            assert_eq!(inv_requests.lock().unwrap().len(), 2);

            // 3. Uncut maker matches cut reused build whose complete inventory is equal.
            maker["steps"] = json!([{"name":"pack","status":"pass","artifacts":["artifacts/pack/a","artifacts/pack/b"]}]);
            rev = builder.doc_update(&key, maker.clone(), rev).await.unwrap();
            lane.in_force(&h, &reused).await.unwrap();
            assert_eq!(inv_requests.lock().unwrap().len(), 3);

            // 4. Cut builds whose inventories differ beyond the cut are refused.
            maker["steps"] = json!([{"name":"pack","status":"pass","artifacts":["artifacts/pack/a"],"artifacts_total":2}]);
            rev = builder.doc_update(&key, maker.clone(), rev).await.unwrap();
            inv_by_id.lock().unwrap().insert(
                reuse_id.into(),
                "artifacts/pack/a\nartifacts/pack/c\n".into(),
            );
            let err = lane.in_force(&h, &reused).await.unwrap_err().to_string();
            assert!(err.contains("different kept pack producer"), "{err}");

            // 5. Cut maker vs uncut reused build missing items beyond the cut is refused.
            reused["steps"] =
                json!([{"name":"pack","status":"pass","artifacts":["artifacts/pack/a"]}]);
            let err = lane.in_force(&h, &reused).await.unwrap_err().to_string();
            assert!(err.contains("different kept pack producer"), "{err}");
        };
        tokio::select! {
            () = test => {}
            () = serve => panic!("builder stream closed"),
        }
    }
}

#[test]
fn diagnostics_age_out_independently_of_passes_and_failures() {
    let root = tempfile::tempdir().unwrap();
    let logs = root.path().join("logs");
    let dir = |n| logs.join(format!("20261218-17223{n}-9c04ee"));
    for n in 0..4 {
        std::fs::create_dir_all(dir(n)).unwrap();
    }
    age_out(root.path(), "20261218-172230-9c04ee").unwrap();
    for n in 1..3 {
        let claim = dir(n).join("claim-1");
        std::fs::create_dir_all(claim.join("work")).unwrap();
        std::fs::create_dir_all(claim.join("scratch")).unwrap();
        std::fs::write(claim.join("summary"), b"diagnostic").unwrap();
        retire_copy(root.path(), &format!("20261218-17223{n}-9c04ee")).unwrap();
        assert!(!claim.join("work").exists() && !claim.join("scratch").exists());
        assert!(claim.join("summary").exists());
    }
    prune_logs(root.path(), 1);
    assert!(dir(0).exists() && !dir(1).exists() && dir(2).exists() && dir(3).exists());
}

#[test]
fn a_failed_output_scan_or_probe_is_distinct_from_missing_output() {
    let root = tempfile::tempdir().unwrap();
    let logs = root.path().join("logs");
    let id = "20261218-172230-9c04ee";
    assert!(unmarked_runs(root.path()).unwrap().is_empty());
    assert!(!unmarked(root.path(), id).unwrap());
    fs::write(&logs, b"not a directory").unwrap();
    assert!(unmarked_runs(root.path()).is_err());
    fs::remove_file(&logs).unwrap();
    let marker = logs.join(id).join(PUBLISHED);
    fs::create_dir_all(&marker).unwrap();
    assert!(unmarked(root.path(), id).is_err());
    assert!(unmarked_runs(root.path()).unwrap().contains(id));
    fs::remove_dir(marker).unwrap();
    assert!(unmarked_runs(root.path()).unwrap().contains(id));
}
