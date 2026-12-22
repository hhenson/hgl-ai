//! Gate builds (docs/build.md BUILD-15): where a repository names local build verdicts,
//! `gh land`, `gh merge-if-clean`, `gh train` and `build gate` ask a builder of each verdict's platform
//! to build the head merged onto the `main` the gate saw, under the current recipe, and
//! read the verdict the builder writes in the key of exactly that (head, `main`, recipe
//! revision): `HGL_VERDICTS/verdict.<repo>.<pr>.<name>.<pair>` (docs/protocol.md §8). A build
//! of anything else writes another key, so it can never displace the one the gate reads; a
//! `main` that moved or a recipe that changed is another key, asked for again. The
//! requester writes no verdict: the builder's hub user alone may.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use hgl_ai_build_client::request::{self, live_builders};
use hgl_ai_build_client::store;
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::build::{
    BUILD_VERSION, BuildJob, BuildStatus, BuilderRecord, VerdictValue, VerdictWord, new_build_id,
    reply_seat, train_build_prefix, verdict_key, verdict_platform, verdict_prefix,
};
use hgl_ai_proto::{Seat, utc_now_stamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub mod ahead;
pub mod at_ready;
pub(crate) mod rerun;
pub mod seat;

use crate::{Error, Result, lock::LandLock, store_err};

/// One local build verdict as the gate reads it, for this head on this `main` under the
/// current recipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerdictState {
    /// The value.
    Pass(String),
    /// The value.
    Fail(String),
    /// A builder is building it, or has it queued: what and where.
    Building(String),
    /// The build this gate asked for did not judge the code: why.
    NotRun(String),
    /// None, and none asked: why, if known.
    Missing(Option<String>),
}

/// How many times one command asks for one verdict of one head on one `main` (the first,
/// and again for a build that was lost).
pub const MAX_ASKS: u32 = 3;

/// The last request for one verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Asked {
    head: String,
    main: String,
    recipe: u64,
    id: String,
    builder: String,
    /// Asks for this head, `main` and recipe so far.
    asks: u32,
    /// Asked again after a build did not run for a missing `[builder.sdk]` key: that retry
    /// is made once (hgl-ai#1690).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sdk_retried: bool,
    /// The tag learned at checkout, retained across dispatch recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sdk_tag: Option<String>,
    /// Why `builder` was chosen (hgl-ai#1928).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    why: String,
}

impl Asked {
    fn message_id(&self) -> String {
        // Queue re-offers know the recipe keys but not the checkout's tag.
        if self.sdk_tag.is_some() {
            format!("sdk-retry-{}", self.id)
        } else {
            format!("train-build-{}", self.id)
        }
    }

    /// The request as a gate reports it.
    fn report(&self) -> String {
        format!("asked {} of {}{}", self.id, self.builder, self.because())
    }

    fn because(&self) -> String {
        if self.why.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.why)
        }
    }
}

/// Ownership at the instant an attempt leaves the shared dispatch. An
/// expired verdict or heartbeat is not proof that the builder has stopped.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Attempt {
    id: String,
    pr: u64,
    ahead: bool,
}

/// Dispatch intent shared across commands. Older train slots omit the originating
/// PR and verdict name, which are implicit in their key.
#[derive(Clone, Serialize, Deserialize)]
struct Dispatch {
    asked: Asked,
    /// A stop won against landing adoption. No new landing may join it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    retiring: bool,
    /// Earlier coordinator attempts of this exact pair, with their own PR.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    previous: Vec<Attempt>,
    /// Main-only manual requests have no queue record to hold the tree
    /// before checkout. This is a scheduling hint, never a verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree: Option<String>,
    #[serde(alias = "fenced_sent")]
    sent: bool,
    /// Cancellation fenced an unsent Ready job against landing adoption.
    /// Until the run is cancelled a Ready retry must still verify delivery.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    recover_send: bool,
    #[serde(default)]
    exhausted: bool,
    #[serde(default)]
    pr: Option<u64>,
    #[serde(default)]
    name: Option<String>,
    /// Owned by the coordinator's Ready ask (hgl-ai#1741).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    at_ready: bool,
    /// Owned by build gate --ahead, separately from the coordinator's Ready asks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    asked_ahead: bool,
    /// The --ahead job stays low priority even if a landing takes ownership.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ahead_priority: bool,
    /// The repository `pr` belongs to. The key is a hash of repository, head, `main` and
    /// recipe, so without it two repositories' same-numbered pull requests at one head
    /// could not be told apart when a build is found by its dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
}

impl Dispatch {
    fn owned(&self) -> Option<Attempt> {
        if !self.asked_ahead && (!self.at_ready || self.ahead_priority) {
            return None;
        }
        Some(Attempt {
            id: self.asked.id.clone(),
            pr: self.pr?,
            ahead: self.asked_ahead,
        })
    }

    /// Carry ownership through the same CAS as the replacement. A landing
    /// that wins first clears ownership, forcing the writer to read again.
    async fn outstanding(&self, bus: &Bus) -> Vec<Attempt> {
        let mut previous = Vec::new();
        for attempt in self.previous.iter().cloned().chain(self.owned()) {
            if !matches!(store::run_get(bus, &attempt.id).await, Ok(Some(run)) if run.status.is_final())
            {
                previous.push(attempt);
            }
        }
        previous
    }
}

/// A hold prevents reconstructing projected bases from Git. The dispatch
/// journal supplies possible bases even before the first builder verdict.
pub(crate) async fn requested_bases_on_hold(
    bus: &Bus,
) -> Result<BTreeMap<String, std::collections::BTreeSet<String>>> {
    let mut bases = BTreeMap::new();
    for key in bus.state_keys("gate.build.").await? {
        if let Some(entry) = bus.state_get(&key).await?
            && let Ok(dispatch) = serde_json::from_str::<Dispatch>(&entry.value)
        {
            bases
                .entry(dispatch.asked.head)
                .or_insert_with(std::collections::BTreeSet::new)
                .insert(dispatch.asked.main);
        }
    }
    Ok(bases)
}

/// All gates share the dispatch intent. Train writes additionally require the landing lock.
#[derive(Clone, Copy)]
pub(crate) enum Requests<'a> {
    Landing(Option<&'a GateBuilds>),
    Ready(&'a GateBuilds, &'a LandLock),
    Train(Option<(&'a GateBuilds, &'a LandLock)>),
    Ahead(&'a GateBuilds, &'a LandLock),
    /// Main-only request outside the active queue. Never take over an ahead job.
    Manual(&'a GateBuilds, &'a LandLock, &'a str),
    /// Read-only ahead poll. An unfinished dispatch needs the writer back.
    InspectAhead,
    /// Read-only manual poll of the coordinator's dispatch pair. A bare
    /// Missing can be refilled. A reason explains why no builder can take it.
    RefillStatus(&'a GateBuilds),
}

impl<'a> Requests<'a> {
    fn publisher(self) -> (Option<&'a GateBuilds>, Option<&'a LandLock>) {
        match self {
            Self::Landing(builds) => (builds, None),
            Self::Ready(builds, lock)
            | Self::Train(Some((builds, lock)))
            | Self::Ahead(builds, lock)
            | Self::Manual(builds, lock, _) => (Some(builds), Some(lock)),
            Self::Train(None) | Self::InspectAhead | Self::RefillStatus(_) => (None, None),
        }
    }
}

/// The commit pair under which a joined job writes its verdict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct VerdictSource {
    head: String,
    base: String,
}

/// The gate builds one `gh land`, `gh merge-if-clean` or `build gate` has asked for. While
/// the build it asked for may still come, it waits for that one and asks nothing more; it
/// asks again only when that build is lost (at most [`MAX_ASKS`] in all).
#[derive(Debug)]
pub struct GateBuilds {
    /// The seat the jobs come from.
    pub sender: Seat,
    /// Who asked, in the summaries.
    pub requester: String,
    asked: Arc<Mutex<BTreeMap<String, Asked>>>,
    /// Each verdict in one Ready claim can join a different live job.
    reused: Mutex<BTreeMap<String, VerdictSource>>,
    /// A projected head can leave the queue before its first dispatch.
    deferred: std::sync::atomic::AtomicBool,
    ahead: Option<Vec<String>>,
    /// Automatic projections share the last free slot across repositories.
    spare_only: bool,
    /// Queue behind landing builds, at Ready or on an explicit --ahead list.
    at_ready: bool,
}

/// A retirement may have won the dispatch after the caller read the PR.
/// Only the forge can confirm that the original head is current again.
pub(crate) trait OpenHead: Sync {
    fn open_head<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
    ) -> futures::future::BoxFuture<'a, Result<Option<String>>>;
}

impl<F: crate::forge::Forge> OpenHead for F {
    fn open_head<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
    ) -> futures::future::BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            let pull = self.fetch_pr(repo, pr).await?;
            Ok((!pull.merged && pull.state == "open").then_some(pull.head))
        })
    }
}

/// What one verdict needs: the gate's pull request, name, head, `main` and the recipe
/// revision on the hub.
struct Want<'a> {
    forge: Option<&'a dyn OpenHead>,
    repo: &'a str,
    pr: u64,
    name: &'a str,
    head: &'a str,
    main: &'a str,
    recipe: u64,
}

impl Want<'_> {
    /// This command's slot for the verdict, whatever head and `main`.
    fn slot(&self) -> String {
        format!("{}{}", verdict_prefix(self.repo, self.pr), self.name)
    }
    fn train_slot(&self) -> String {
        format!("{}{}", train_build_prefix(self.repo, self.pr), self.name)
    }
    /// The dispatch intent all gates of this head, `main`, recipe and platform share.
    fn pair(&self, platform: impl std::fmt::Display) -> String {
        let of = format!(
            "{} {} {} r{} {platform}",
            self.repo, self.head, self.main, self.recipe
        );
        format!("gate.build.{}", hex::encode(&Sha256::digest(of)[..16]))
    }
    fn matches(&self, a: &Asked) -> bool {
        a.head == self.head && a.main == self.main && a.recipe == self.recipe
    }
    fn current_dispatch(&self, d: &Dispatch, created: i64) -> bool {
        let cutoff = chrono::Utc::now().timestamp() - hgl_ai_bus::NOTES_MAX_AGE.as_secs() as i64;
        self.matches(&d.asked) && (d.exhausted || created > cutoff)
    }
    fn key(&self) -> String {
        verdict_key(
            self.repo,
            self.pr,
            self.name,
            self.head,
            self.main,
            self.recipe,
        )
    }
}

impl GateBuilds {
    pub fn new(sender: Seat, requester: impl Into<String>) -> GateBuilds {
        GateBuilds {
            sender,
            requester: requester.into(),
            asked: Arc::default(),
            reused: Mutex::default(),
            deferred: Default::default(),
            ahead: None,
            spare_only: false,
            at_ready: false,
        }
    }

    /// The builds the coordinator asks for at a pull request's Ready (hgl-ai#1741): marked
    /// so that a builder starts a landing's first, and so that a later Ready may stop them.
    pub fn at_ready(sender: Seat, requester: impl Into<String>) -> GateBuilds {
        GateBuilds {
            at_ready: true,
            ..GateBuilds::new(sender, requester)
        }
    }

    pub(crate) fn ahead(&self, parts: &[String]) -> Self {
        let mut builds = Self::new(self.sender.clone(), &self.requester);
        builds.ahead = Some(parts.to_vec());
        builds.spare_only = true;
        builds
    }

    fn supports_base(&self, builder: &BuilderRecord) -> bool {
        self.ahead.as_ref().is_none_or(Vec::is_empty) || builder.projected_bases
    }

    /// The build asked for `w`'s exact head, `main` and recipe, if any.
    fn asked(&self, w: &Want<'_>) -> Option<Asked> {
        self.asked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&w.slot())
            .filter(|a| w.matches(a))
            .cloned()
    }

    fn job(&self, w: &Want<'_>, id: &str) -> Result<BuildJob> {
        Ok(BuildJob {
            measurement: false,
            worktree_trigger: None,
            at_ready: self.at_ready,
            train_base: self.ahead.clone().unwrap_or_default(),
            v: BUILD_VERSION,
            id: id.to_string(),
            repo: w.repo.to_string(),
            head: w.head.to_string(),
            base: Some(w.main.to_string()),
            issue: w.pr,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: Some(w.name.to_string()),
            full: false,
            reply_to: reply_seat(id)?,
            notify: None,
            requester: self.requester.clone(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch(
        &self,
        bus: &Bus,
        w: &Want<'_>,
        requests: Requests<'_>,
        builder: &BuilderRecord,
        asked: &Asked,
        recovering: bool,
        at_ready: bool,
    ) -> Result<bool> {
        let (_, lock) = requests.publisher();
        let id = asked.id.as_str();
        hgl_ai_proto::build::check_build_id(id)?;
        let msg_id = asked.message_id();
        if recovering
            && bus
                .retained_note(Some(&builder.inbox), 1, &msg_id)
                .await?
                .is_some()
        {
            return Ok(true);
        }
        let mut job = self.job(w, id)?;
        job.at_ready = at_ready;
        let note = request::note(self.sender.clone(), builder, &job).map_err(store_err)?;
        let run = hgl_ai_build_client::store::run_get(bus, id)
            .await
            .map_err(store_err)?;
        if run
            .as_ref()
            .is_some_and(|s| s.status != BuildStatus::Queued)
        {
            return Ok(true);
        }
        if recovering
            && self.ahead.is_some()
            && (!self.supports_base(builder)
                || self.spare_only
                    && Box::pin(spare_builders(bus, vec![builder.clone()], builder.platform))
                        .await?
                        .is_empty())
        {
            return Ok(false);
        }
        if run.is_none() {
            confirm_dispatch(bus, lock).await?;
            let mut summary = request::queued(&job, builder);
            summary.recipe_rev = Some(w.recipe);
            match store::run_update(bus, &summary, 0).await {
                Ok(()) => {}
                Err(store::StoreError::Bus(BusError::Conflict { .. })) => {}
                Err(e) => return Err(store_err(e)),
            }
        }
        if matches!(
            requests,
            Requests::Ready(..) | Requests::Manual(..) | Requests::Ahead(..)
        ) {
            // Reserve *before* confirming. The next owner's pre-scan marker
            // closes this position even if we stall inside the send. An
            // unrelated note also conflicts, so try_verdict_for re-reads
            // the intent and confirms the lease again on recovery.
            let position = bus.reserve_note_position().await?;
            confirm_dispatch(bus, lock).await?;
            bus.send_with_id_after(&note, &msg_id, &position).await?;
        } else {
            confirm_dispatch(bus, lock).await?;
            bus.send_with_id(&note, &msg_id).await?;
        }
        Ok(true)
    }
}

async fn confirm_dispatch(bus: &Bus, lock: Option<&LandLock>) -> Result<()> {
    let Some(lock) = lock else {
        return Ok(());
    };
    if crate::guard::hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train build request").await
}

/// Builder `label` serves: its record is on the hub (it expires two minutes after its last
/// heartbeat) and it is not retired.
fn alive(builders: &[BuilderRecord], label: &str) -> bool {
    builders
        .iter()
        .any(|b| b.label == label && b.power.awake() && b.state != "retired")
}

/// A drain keeps its queue, including across a scheduled remote outage.
fn keeps_queue(builders: &[BuilderRecord], label: &str) -> bool {
    builders.iter().any(|b| {
        b.label == label
            && b.power.awake()
            && (b.state == "draining" || (b.state == "active" && b.reachable))
    })
}

/// Could the coordinator publish here once the current work finishes?
fn eligible_after_work(builder: &BuilderRecord) -> bool {
    let mut idle = builder.clone();
    idle.busy = 0;
    idle.ready()
}

/// What exact (head, base) pairs gave. Commits never change, so a reader that looks again
/// can keep these. A failed read is not kept: the next asks again.
#[derive(Default)]
pub(crate) struct PairReads {
    trees: Mutex<BTreeMap<(String, String), String>>,
    /// The paths each landing tree changes against its base.
    deltas: Mutex<BTreeMap<(String, String), Vec<String>>>,
}

/// The trees that would land, read from the repository's remote once per (head, base)
/// (hgl-ai#600). One gate evaluation shares one across its verdict names.
pub(crate) struct LandingTrees {
    url: String,
    /// `None`: the repository's credential cannot be read, so no tree is read.
    auth: Option<crate::forge::FetchAuth>,
    seen: Mutex<BTreeMap<(String, String), Option<String>>>,
    /// The pairs (head, `main`) known to be release cuts: a reused pass must show the
    /// release steps passed (hgl-ai#2441).
    release: Mutex<std::collections::BTreeSet<(String, String)>>,
    /// A scratch repository and the commits it holds: a pair of them needs no fetch.
    held: Option<(Arc<tempfile::TempDir>, BTreeSet<String>)>,
    kept: Arc<PairReads>,
    /// Classifications given with the pair, for a reader with no Git remote of its own (a
    /// queue position, classified when its projection was at hand).
    seeded: Mutex<BTreeMap<(String, String), crate::gate::release::Cut>>,
}

/// Whether `url` uses HTTP(S) transport (where another forge carries its profile
/// `Authorization` header; SSH and local URLs use their own transport credentials).
fn is_http_url(url: &str) -> bool {
    url.get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || url
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
}

/// The Git fetch credential for `repo` at `url`: a Forgejo HTTP(S) remote uses the
/// profile's `Authorization` header (never GitHub's token); a Forgejo SSH or local URL
/// uses its own transport credentials with no HTTP header and no `gh` helper; a GitHub
/// repository uses its own profile token or `token` (hgl-ai#1894, hgl-ai#1898).
pub(crate) fn remote_fetch_auth(
    s: &crate::Settings,
    repo: &str,
    token: Option<&str>,
    url: &str,
) -> crate::Result<crate::forge::FetchAuth> {
    if !s.github_serves(repo) && !is_http_url(url) {
        return Ok(crate::forge::FetchAuth::Github(None));
    }
    crate::forge::fetch_auth(token, s, repo)
}

impl LandingTrees {
    /// Read from a local repository (such as a projected merge-train base), with no remote
    /// credential (hgl-ai#1898).
    pub(crate) fn local(url: String) -> LandingTrees {
        LandingTrees {
            url,
            auth: Some(crate::forge::FetchAuth::Github(None)),
            seen: Mutex::new(BTreeMap::new()),
            release: Mutex::default(),
            held: None,
            kept: Arc::default(),
            seeded: Mutex::default(),
        }
    }

    /// The trees read from `repo`'s own remote with its Git read credential: another
    /// forge's profile header for HTTP(S), transport credentials for SSH, never GitHub's
    /// `token` (hgl-ai#1894, hgl-ai#1898).
    pub(crate) fn for_repo(s: &crate::Settings, repo: &str, token: Option<&str>) -> LandingTrees {
        Self::for_url(s, repo, token, s.clone_url_for(repo))
    }

    /// The trees read from `url` using `repo`'s repository-scoped Git read credential.
    pub(crate) fn for_url(
        s: &crate::Settings,
        repo: &str,
        token: Option<&str>,
        url: String,
    ) -> LandingTrees {
        let auth = remote_fetch_auth(s, repo, token, &url).ok();
        LandingTrees {
            url,
            auth,
            seen: Mutex::new(BTreeMap::new()),
            release: Mutex::default(),
            held: None,
            kept: Arc::default(),
            seeded: Mutex::default(),
        }
    }

    /// Read from `projected` when present (a local projected repository, which needs no
    /// remote header), else from `repo`'s own remote with its Git read credential
    /// (hgl-ai#1898).
    pub(crate) fn for_repo_or_local(
        s: &crate::Settings,
        repo: &str,
        token: Option<&str>,
        projected: Option<&str>,
    ) -> LandingTrees {
        match projected {
            Some(url) => Self::local(url.to_owned()),
            None => Self::for_repo(s, repo, token),
        }
    }

    /// Read pairs of `commits` in `dir`, which holds them, and keep what is read in `kept`.
    pub(crate) fn within(
        mut self,
        dir: Arc<tempfile::TempDir>,
        commits: BTreeSet<String>,
        kept: Arc<PairReads>,
    ) -> LandingTrees {
        self.held = Some((dir, commits));
        self.kept = kept;
        self
    }

    fn held(&self, head: &str, base: &str) -> Option<&std::path::Path> {
        self.held
            .as_ref()
            .filter(|(_, commits)| commits.contains(head) && commits.contains(base))
            .map(|(dir, _)| dir.path())
    }

    /// Whether `head` merged onto `base` is a release cut under `release`: by the paths of
    /// the landing tree against `base`, the delta a builder compares, read once per pair. A
    /// comparison that cannot be made says why. A cut is marked for [`same_tree`].
    pub(crate) async fn release_cut(
        &self,
        release: &hgl_ai_build_client::recipe::Release,
        head: &str,
        base: &str,
    ) -> crate::gate::release::Cut {
        use crate::gate::release::Cut;
        let pair = (head.to_owned(), base.to_owned());
        let seeded = self
            .seeded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pair)
            .cloned();
        let cut = match seeded {
            Some(cut) => cut,
            None => match self.delta(head, base).await {
                Ok(paths) if paths.iter().any(|p| release.covers(p)) => Cut::Yes,
                Ok(_) => Cut::No,
                Err(why) => Cut::Unknown(why),
            },
        };
        // Only a known cut is marked: where the status is unknown no pass counts at all.
        let mut marked = self.release.lock().unwrap_or_else(|e| e.into_inner());
        if cut == Cut::Yes {
            marked.insert(pair);
        } else {
            marked.remove(&pair);
        }
        cut
    }

    /// The paths the landing tree of `head` on `base` changes against `base`.
    async fn delta(&self, head: &str, base: &str) -> std::result::Result<Vec<String>, String> {
        let pair = (head.to_owned(), base.to_owned());
        if let Some(paths) = self
            .kept
            .deltas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pair)
        {
            return Ok(paths.clone());
        }
        let read = match (self.held(head, base), &self.auth) {
            (Some(dir), _) => crate::land::history::landing_paths_in(dir, head, base).await,
            (None, Some(auth)) => {
                crate::land::history::landing_paths(&self.url, head, base, auth.git_read()).await
            }
            (None, None) => return Err("no Git read credential".into()),
        };
        let paths = read
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "the head does not merge onto main".to_string())?;
        self.kept
            .deltas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pair, paths.clone());
        Ok(paths)
    }

    /// Give the classification of a pair read elsewhere (see `seeded`).
    pub(crate) fn seed_cut(&self, head: &str, base: &str, cut: crate::gate::release::Cut) {
        self.seeded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((head.to_owned(), base.to_owned()), cut);
    }

    fn release_marked(&self, head: &str, base: &str) -> bool {
        self.release
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(head.to_owned(), base.to_owned()))
    }

    /// Reuse a prediction from the authenticated scratch fetch of these exact commits.
    pub(crate) fn remember(&self, head: &str, base: &str, tree: Option<String>) {
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((head.to_owned(), base.to_owned()), tree);
    }

    /// The tree of `head` merged onto `base`; `None` on a conflict or when Git cannot say,
    /// so the gate asks for a build as it would without this.
    pub(crate) async fn of(&self, head: &str, base: &str) -> Option<String> {
        let pair = (head.to_string(), base.to_string());
        if let Some(t) = self
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pair)
        {
            return t.clone();
        }
        let kept = self
            .kept
            .trees
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pair)
            .cloned();
        let tree = match (kept, self.held(head, base), &self.auth) {
            (Some(tree), ..) => Some(tree),
            (_, Some(dir), _) => crate::land::history::merged_tree_in(dir, head, base)
                .await
                .ok()
                .flatten(),
            (_, _, Some(auth)) => {
                crate::land::history::merged_tree_as(&self.url, head, base, auth.git_read())
                    .await
                    .ok()
                    .flatten()
            }
            _ => None,
        };
        if let Some(tree) = &tree {
            self.kept
                .trees
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(pair, tree.clone());
        }
        self.remember(head, base, tree.clone());
        tree
    }

    /// The root tree of the commit `base` (hgl-ai#2932): what it merges onto itself.
    pub(crate) async fn base_tree(&self, base: &str) -> Option<String> {
        self.of(base, base).await
    }

    /// Give the root tree of `base` read elsewhere, or that it is not known.
    pub(crate) fn remember_base(&self, base: &str, tree: Option<String>) {
        self.remember(base, base, tree);
    }

    /// Read the root tree of `base` once from the scratch repository `dir`, which has it. An
    /// unread one stays unknown here, for [`Self::base_tree`] to fetch.
    pub(crate) async fn seed_base(&self, dir: &std::path::Path, base: &str) {
        use crate::land::history::{Prediction, merge_tree};
        let pair = (base.to_owned(), base.to_owned());
        let known = self
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&pair);
        if !known && let Ok(Prediction::Clean(tree)) = merge_tree(dir, base, base).await {
            self.remember_base(base, Some(tree));
        }
    }
}

/// hgl-ai#600: a `pass` this pull request's builder wrote under the current recipe for a
/// build whose merged tree is the tree `w.head` on `w.main` would land: the same content
/// built the same way, including the same base content when a step requires it. Each
/// candidate must sit in its own (head, `main`, recipe) key and be its build's current writer's, as the
/// exact key reads it ([`hgl_ai_build_client::store::effective_verdict`]). A `fail` of that tree under the recipe refuses
/// reuse, so the gate builds again as it would without this. Git is read only when a
/// candidate exists.
async fn same_tree(bus: &Bus, trees: &LandingTrees, w: &Want<'_>) -> Result<Option<VerdictState>> {
    let mut found = tree_verdicts(bus, trees, w, false).await?;
    // A reduced pass of this tree is no pass of a release cut: ask for the nightly's.
    if trees.release_marked(w.head, w.main) {
        only_release_passes(&mut found);
    }
    if found.is_empty() {
        return Ok(None);
    }
    let Some(tree) = trees.of(w.head, w.main).await else {
        return Ok(None);
    };
    Ok(reuse(&found, &tree))
}

/// A tree alone cannot identify the input to a comparison step: it also reads its base's.
pub(crate) fn requires_base(
    recipe: &hgl_ai_build_client::Recipe,
    platform: Option<hgl_ai_proto::build::Platform>,
) -> bool {
    recipe
        .steps
        .iter()
        .any(|step| step.requires_base() && platform.is_none_or(|p| step.applies(p)))
}

/// Whether a pass is tied to its base commit: some comparison step of the recipe has not
/// opted in to a comparison of trees (hgl-ai#2932).
fn binds_base_commit(
    recipe: &hgl_ai_build_client::Recipe,
    platform: Option<hgl_ai_proto::build::Platform>,
) -> bool {
    recipe.steps.iter().any(|step| {
        step.requires_base()
            && !step.compares_base_tree()
            && platform.is_none_or(|p| step.applies(p))
    })
}

async fn tree_verdicts(
    bus: &Bus,
    trees: &LandingTrees,
    w: &Want<'_>,
    include_own: bool,
) -> Result<Vec<(String, VerdictValue)>> {
    let prefix = format!("{}{}.", verdict_prefix(w.repo, w.pr), w.name);
    let own = w.key();
    let mut found = Vec::new();
    for key in bus.verdict_keys(&prefix).await? {
        if (!include_own && key == own) || key[prefix.len()..].contains('.') {
            continue;
        }
        let Some(e) = bus.verdict_get(&key).await? else {
            continue;
        };
        let raw = e.value.trim().to_string();
        // A displaced builder's value judges nothing (it reads as `running`, no tree).
        let Some(v) = Box::pin(hgl_ai_build_client::store::effective_verdict(bus, &raw))
            .await
            .map_err(store_err)?
        else {
            continue;
        };
        if v.judged()
            && v.recipe == Some(w.recipe)
            && v.tree.is_some()
            && verdict_key(w.repo, w.pr, w.name, &v.head, &v.main, w.recipe) == key
        {
            let pair = Want {
                head: &v.head,
                main: &v.main,
                ..*w
            };
            if let Some(r) = Box::pin(rerun::replacement(bus, &pair, &v)).await? {
                // An ordinary rerun clears its own failure only. It cannot
                // supply a gate verdict for another projection of this tree.
                if key == own {
                    found.push((r.pass.render(), r.pass));
                }
            } else {
                found.push((raw, v));
            }
        }
    }
    // Both landing and ahead use these candidates. Read the exact recipe only
    // for a pass across bases. Never discard a failure that would veto reuse.
    let across_bases = |v: &VerdictValue| v.word == VerdictWord::Pass && v.main != w.main;
    if found.iter().any(|(_, v)| across_bases(v)) {
        let stored = store::recipe_get(bus, w.repo, Some(w.recipe))
            .await
            .map_err(store_err)?;
        let platform = verdict_platform(w.name);
        if stored
            .as_ref()
            .is_none_or(|r| binds_base_commit(&r.recipe, platform))
        {
            found.retain(|(_, v)| !across_bases(v));
        } else if stored.is_some_and(|r| requires_base(&r.recipe, platform)) {
            // The steps compared the merged tree with its base's tree: a projected base and
            // the main that landed are the same comparison when both trees are the same
            // (hgl-ai#2932). The builder's completion must prove both.
            let mut kept = Vec::new();
            for (raw, v) in found {
                if across_bases(&v) {
                    let key = verdict_key(w.repo, w.pr, w.name, &v.head, &v.main, w.recipe);
                    if v.base_tree.is_none()
                        || v.base_tree != trees.base_tree(w.main).await
                        || !store::rerun::verified_comparison(bus, &key, &v)
                            .await
                            .map_err(store_err)?
                    {
                        continue;
                    }
                }
                kept.push((raw, v));
            }
            found = kept;
        }
    }
    Ok(found)
}

/// The builds whose pass on another base the gate accepts for verdict `name` of `head` on
/// `main`, which land `tree`: none where a failure of that tree vetoes. A Land citation of
/// a projected pass covers a required verdict only from here (hgl-ai#2932).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn projected_passes(
    bus: &Bus,
    trees: &LandingTrees,
    repo: &str,
    pr: u64,
    name: &str,
    head: &str,
    main: &str,
    recipe: u64,
    tree: &str,
    cut: &crate::gate::release::Cut,
) -> Result<Vec<VerdictValue>> {
    let w = Want {
        forge: None,
        repo,
        pr,
        name,
        head,
        main,
        recipe,
    };
    let mut found = tree_verdicts(bus, trees, &w, true).await?;
    passes_held(&mut found, cut);
    if reuse(&found, tree).is_none() {
        return Ok(Vec::new());
    }
    Ok(found
        .into_iter()
        .map(|(_, v)| v)
        .filter(|v| v.main != main && v.tree.as_deref() == Some(tree))
        .collect())
}

/// A release cut reuses only a pass that shows the release steps passed (hgl-ai#2441): a
/// reduced pass of the tree, made when its pair was no cut, is dropped so that the gate
/// asks for the nightly's. A fail of the tree still counts.
fn only_release_passes(found: &mut Vec<(String, VerdictValue)>) {
    found.retain(|(_, v)| v.word != VerdictWord::Pass || v.release);
}

/// Keep of the judged `found` values the passes a pull request that is `cut` accepts
/// (hgl-ai#2441): the release passes of a cut, none where it could not be classified.
pub(crate) fn passes_held(
    found: &mut Vec<(String, VerdictValue)>,
    cut: &crate::gate::release::Cut,
) {
    use crate::gate::release::Cut;
    match cut {
        Cut::No => {}
        Cut::Yes => only_release_passes(found),
        Cut::Unknown(_) => found.retain(|(_, v)| v.word != VerdictWord::Pass),
    }
}

/// The reused state among judged `found` values for `tree`: a `pass` when no `fail` of the
/// same tree contradicts it.
fn reuse(found: &[(String, VerdictValue)], tree: &str) -> Option<VerdictState> {
    let same: Vec<_> = found
        .iter()
        .filter(|(_, v)| v.tree.as_deref() == Some(tree))
        .collect();
    if same.iter().any(|(_, v)| v.word != VerdictWord::Pass) {
        return None;
    }
    same.first().map(|(raw, _)| VerdictState::Pass(raw.clone()))
}

/// The gate's read of verdict `name` for `head` on `main` under the pinned `recipe`,
/// asking for nothing (hgl-ai#2553), with each pass it could rest on: the one it chose
/// first, then, for a same-tree reuse, the other passes of that tree reuse accepts.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn landing_passes(
    bus: &Bus,
    trees: &LandingTrees,
    repo: &str,
    pr: u64,
    name: &str,
    head: &str,
    main: &str,
    recipe: u64,
) -> Result<(VerdictState, Vec<String>)> {
    let w = Want {
        forge: None,
        repo,
        pr,
        name,
        head,
        main,
        recipe,
    };
    let state = Box::pin(verdict_for(bus, Requests::Landing(None), Some(trees), &w)).await?;
    let VerdictState::Pass(chosen) = &state else {
        return Ok((state, Vec::new()));
    };
    let mut passes = vec![chosen.clone()];
    // An exact pass of the pair, or a shared dispatch's, is the only one.
    let (raw, value) = Box::pin(read(bus, &w.key(), &w)).await?;
    if judged(&raw, &value, &w).is_none() {
        let mut found = Box::pin(tree_verdicts(bus, trees, &w, false)).await?;
        if trees.release_marked(head, main) {
            only_release_passes(&mut found);
        }
        let cut = crate::gate::release::cut_of(bus, trees, repo, head, main, Some(recipe)).await?;
        passes_held(&mut found, &cut);
        if found.iter().any(|(r, _)| r == chosen)
            && let Some(tree) = trees.of(head, main).await
        {
            passes.extend(
                found
                    .into_iter()
                    .filter(|(r, v)| {
                        r != chosen
                            && v.word == VerdictWord::Pass
                            && v.tree.as_deref() == Some(tree.as_str())
                    })
                    .map(|(r, _)| r),
            );
        }
    }
    Ok((state, passes))
}

/// The value in `key`: its text and what it says.
async fn read(bus: &Bus, key: &str, w: &Want<'_>) -> Result<(String, Option<VerdictValue>)> {
    let (raw, value) = Box::pin(read_recorded(bus, key, w)).await?;
    if let Some(v) = &value
        && let Some(r) = Box::pin(rerun::replacement(bus, w, v)).await?
    {
        return Ok((r.pass.render(), Some(r.pass)));
    }
    Ok((raw, value))
}

async fn read_recorded(
    bus: &Bus,
    key: &str,
    w: &Want<'_>,
) -> Result<(String, Option<VerdictValue>)> {
    store::read_recorded(bus, key, w.head, w.main)
        .await
        .map_err(store_err)
}

/// Follow the original request across builder handoffs, including a displaced
/// verdict whose builder was cleared by effective_verdict.
async fn observed_build<'a>(
    bus: &Bus,
    origin: &Want<'_>,
    dispatch: Option<&'a Dispatch>,
    value: Option<&'a VerdictValue>,
) -> Result<Option<Placement<'a>>> {
    let Some(id) = dispatch
        .map(|d| d.asked.id.as_str())
        .or_else(|| value?.id.as_deref())
    else {
        return Ok(None);
    };
    if hgl_ai_proto::build::check_build_id(id).is_ok()
        && let Some(m) = Box::pin(request::movement(bus, id))
            .await
            .map_err(store_err)?
        && m.job.repo == origin.repo
        && m.job.head == origin.head
        && m.job.base.as_deref() == Some(origin.main)
        && m.job.verdict.as_deref() == Some(origin.name)
        && m.job.issue == origin.pr
        && m.job.recipe_rev.is_none_or(|rev| rev == origin.recipe)
    {
        // A handoff can displace the saved verdict after effective_verdict
        // checked it. A demoted verdict already has no builder or deadline.
        let displaced_verdict = value.is_some_and(|v| {
            v.id.as_deref() == Some(id) && v.builder.is_some() && !m.owns_verdict(v)
        });
        let label = match m.to.or(m.from) {
            Some(label) => Some(label),
            None => store::run_get(bus, id)
                .await
                .map_err(store_err)?
                .filter(|s| s.status == BuildStatus::NotRun)
                .map(|s| s.host),
        };
        return Ok(label.map(|label| Placement {
            id,
            label,
            through: Some(m.through),
            displaced_verdict,
        }));
    }
    Ok(dispatch
        .map(|d| &d.asked.builder)
        .or_else(|| value?.builder.as_ref())
        .map(|label| Placement {
            id,
            label: label.clone(),
            through: None,
            displaced_verdict: false,
        }))
}

#[derive(PartialEq, Eq)]
struct Placement<'a> {
    id: &'a str,
    label: String,
    // A later delivery can return to the same builder.
    through: Option<u64>,
    displaced_verdict: bool,
}

#[cfg(all(test, feature = "integration-tests"))]
#[derive(Default)]
pub(crate) struct ReadPause {
    pub reached: tokio::sync::Notify,
    pub resume: tokio::sync::Notify,
}

#[cfg(all(test, feature = "integration-tests"))]
type PauseOnce = std::cell::Cell<Option<Arc<ReadPause>>>;

#[cfg(all(test, feature = "integration-tests"))]
tokio::task_local! {
    pub(crate) static AFTER_VERDICT: PauseOnce;
    pub(crate) static WRITER_AFTER_VERDICT: PauseOnce;
    pub(crate) static AFTER_PLACEMENT: PauseOnce;
    pub(crate) static AFTER_SUMMARY: PauseOnce;
}

#[cfg(all(test, feature = "integration-tests"))]
async fn pause_read(point: &'static tokio::task::LocalKey<PauseOnce>) {
    if let Ok(Some(pause)) = point.try_with(std::cell::Cell::take) {
        pause.reached.notify_one();
        pause.resume.notified().await;
    }
}

/// A verdict as the console shows it: `pass`, `fail`, `queued`, `building`, `not run` or
/// `missing`, with the builder and job where known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Observed {
    pub state: &'static str,
    pub builder: Option<String>,
    pub job: Option<String>,
}

impl Observed {
    pub(crate) fn missing() -> Observed {
        Observed {
            state: "missing",
            builder: None,
            job: None,
        }
    }
}

/// Where the verdict `name` of exactly `head` on `main` under `recipe` stands. Reads only:
/// asks for no build and changes nothing.
pub(crate) async fn observe(
    bus: &Bus,
    repo: &str,
    pr: u64,
    name: &str,
    head: &str,
    main: &str,
    recipe: u64,
) -> Result<Observed> {
    let Some(platform) = verdict_platform(name) else {
        return Ok(Observed::missing());
    };
    let w = Want {
        forge: None,
        repo,
        pr,
        name,
        head,
        main,
        recipe,
    };
    // The dispatch intent as `resolve` takes it: of this pair, and not aged out.
    let dispatch = bus.state_get(&w.pair(platform)).await?.and_then(|e| {
        serde_json::from_str::<Dispatch>(&e.value)
            .ok()
            .filter(|d| w.current_dispatch(d, e.created))
    });
    // Another pull request's request for the same pair: its key holds the verdict.
    let origin = Want {
        pr: dispatch.as_ref().and_then(|d| d.pr).unwrap_or(pr),
        name: dispatch
            .as_ref()
            .and_then(|d| d.name.as_deref())
            .unwrap_or(name),
        ..w
    };
    let value = read(bus, &origin.key(), &origin)
        .await?
        .1
        .filter(|v| v.is_for(head, main));
    let own = if origin.pr != pr || origin.name != name {
        read(bus, &w.key(), &w)
            .await?
            .1
            .filter(|v| v.is_for(head, main) && v.judged())
    } else {
        None
    };
    let judged_of = |v: &VerdictValue| Observed {
        state: if v.word == VerdictWord::Pass {
            "pass"
        } else {
            "fail"
        },
        builder: v.builder.clone(),
        job: v.id.clone(),
    };
    if let Some(v) = own.iter().chain(&value).find(|v| v.judged()) {
        return Ok(judged_of(v));
    }
    // A value of an earlier attempt says nothing of the one asked for now.
    let ours = value.filter(|v| {
        dispatch
            .as_ref()
            .is_none_or(|d| v.id.as_deref() == Some(&d.asked.id))
    });
    let asked = Box::pin(observed_build(
        bus,
        &origin,
        dispatch.as_ref(),
        ours.as_ref(),
    ))
    .await?
    .map(|p| (p.id.to_owned(), p.label));
    let of = |state: &'static str, asked: Option<(String, String)>| {
        let (job, builder) = asked.unzip();
        Observed {
            state,
            builder,
            job,
        }
    };
    if dispatch.as_ref().is_some_and(|d| d.exhausted) {
        return Ok(of("not run", asked));
    }
    let refused = ours.as_ref().filter(|v| v.word == VerdictWord::NotRun);
    let Some((id, label)) = asked.clone() else {
        return Ok(of(refused.map_or("missing", |_| "not run"), None));
    };
    let run = store::run_get(bus, &id)
        .await
        .map_err(store_err)?
        .filter(|s| {
            s.repo == repo
                && s.head.as_deref() == Some(head)
                && s.base.as_deref() == Some(main)
                && s.host == label
        });
    let status = run.as_ref().map(|r| r.status);
    if refused.is_some() || matches!(status, Some(BuildStatus::NotRun | BuildStatus::Stopped)) {
        let reason = run
            .as_ref()
            .and_then(|r| r.not_run_reason())
            .or_else(|| refused.and_then(|v| v.reason.clone()));
        // These the gate asks again; a missing SDK, on any step, once elsewhere
        // (hgl-ai#1690).
        let sdk_missing = reason.as_deref().and_then(request::missing_sdk).is_some()
            || run
                .as_ref()
                .is_some_and(|r| !request::summary_missing_sdks(r).is_empty());
        let sdk_retry = sdk_missing && !dispatch.as_ref().is_some_and(|d| d.asked.sdk_retried);
        return Ok(match reason.as_deref() {
            Some(why) if store::requested_stop(why) => Observed::missing(),
            Some(reason)
                if matches!(reason, store::CARGO_CACHE_MISS | store::ABANDONED)
                    || store::cancelled(reason) =>
            {
                Observed::missing()
            }
            _ if sdk_retry => Observed::missing(),
            _ => of("not run", asked),
        });
    }
    let builders = live_builders(bus).await?;
    if status.is_none_or(|s| !s.is_final())
        && builders
            .iter()
            .any(|b| b.label == label && !b.power.awake())
    {
        return Ok(of("building", asked));
    }
    if ours.as_ref().is_some_and(|v| v.expired(&utc_now_stamp())) {
        return Ok(Observed::missing());
    }
    if status.is_some_and(|s| s.is_final()) {
        // A final verdict is published before the summary. Re-read across the race.
        let again = read(bus, &origin.key(), &origin).await?.1;
        return Ok(again
            .filter(|v| v.is_for(head, main) && v.judged())
            .map_or_else(Observed::missing, |v| judged_of(&v)));
    }
    let queued = status == Some(BuildStatus::Queued);
    if !alive(&builders, &label) || (queued && !keeps_queue(&builders, &label)) {
        return Ok(Observed::missing());
    }
    let running = status == Some(BuildStatus::Running)
        || ours.is_some_and(|v| v.word == VerdictWord::Running);
    Ok(of(
        if running && !queued {
            "building"
        } else {
            "queued"
        },
        asked,
    ))
}

/// `pass` or `fail` for the pair: the gate's answer.
fn judged(raw: &str, v: &Option<VerdictValue>, w: &Want<'_>) -> Option<VerdictState> {
    let v = v.as_ref().filter(|v| v.is_for(w.head, w.main))?;
    match v.word {
        VerdictWord::Pass => Some(VerdictState::Pass(raw.to_string())),
        VerdictWord::Fail => Some(VerdictState::Fail(raw.to_string())),
        _ => None,
    }
}

/// The verdict `name` of `repo#pr` for `head` on `main` under the hub's current recipe.
/// With `builds` (the gate acts), one neither judged nor being built is asked for; a build
/// this command asked for is waited for while it may come, and asked again (on another live
/// builder) when it is lost: its builder gone, its `running` value past its bound, or an end
/// without its verdict.
#[allow(clippy::too_many_arguments)]
pub async fn verdict_state(
    bus: Option<&Bus>,
    builds: Option<&GateBuilds>,
    repo: &str,
    pr: u64,
    name: &str,
    head: &str,
    main: &str,
) -> Result<VerdictState> {
    verdict_state_with(
        bus,
        Requests::Landing(builds),
        None,
        repo,
        pr,
        name,
        head,
        main,
    )
    .await
}

/// [`verdict_state`] for a gate that may act. With `trees`, a `pass` of the tree that would
/// land counts before any build is asked (hgl-ai#600).
#[allow(clippy::too_many_arguments)]
pub(crate) fn verdict_state_with(
    bus: Option<&Bus>,
    requests: Requests<'_>,
    trees: Option<&LandingTrees>,
    repo: &str,
    pr: u64,
    name: &str,
    head: &str,
    main: &str,
) -> impl Future<Output = Result<VerdictState>> {
    verdict_state_checked(bus, requests, trees, None, repo, pr, name, head, main)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn verdict_state_checked(
    bus: Option<&Bus>,
    requests: Requests<'_>,
    trees: Option<&LandingTrees>,
    forge: Option<&dyn OpenHead>,
    repo: &str,
    pr: u64,
    name: &str,
    head: &str,
    main: &str,
) -> Result<VerdictState> {
    let Some(bus) = bus else {
        return Ok(VerdictState::Missing(None));
    };
    if let Requests::Train(Some((_, lock))) = requests
        && lock.name() != hgl_ai_proto::land_lock_key(repo)
    {
        return Err(Error::Invalid(
            "wrong landing lock for train build request".into(),
        ));
    }
    // The gate needs the current recipe's verdict: an update asks again (BUILD-15).
    let Some(recipe) = hgl_ai_build_client::store::recipe_get(bus, repo, None)
        .await
        .map_err(store_err)?
    else {
        return Ok(VerdictState::Missing(Some(format!(
            "no recipe for {repo} on the hub"
        ))));
    };
    let w = Want {
        forge,
        repo,
        pr,
        name,
        head,
        main,
        recipe: recipe.revision,
    };
    verdict_for(bus, requests, trees, &w).await
}

/// A repeated pass with identical text is still a different authorization.
/// Retain the selected pair, its source revisions and any builder handoff.
#[derive(PartialEq, Eq)]
pub(crate) struct DispatchPass {
    pub raw: String,
    key: String,
    dispatch: Option<(String, u64)>,
    current: Option<u64>,
    legacy: Option<u64>,
    rerun: Option<u64>,
    run: Option<u64>,
    movement: Option<u64>,
}

/// Follow resolve's read path without taking ownership or scheduling a build.
/// A legacy queued job has no dispatch row, so retain its ID with revision zero.
async fn shared_dispatch(
    bus: &Bus,
    w: &Want<'_>,
    value: Option<VerdictValue>,
) -> Result<Option<(Dispatch, u64)>> {
    let Some(platform) = verdict_platform(w.name) else {
        return Ok(None);
    };
    let (entry, revision) = Box::pin(dispatch_for(bus, w, &w.pair(platform))).await?;
    if let Some((d, e)) = entry
        && w.current_dispatch(&d, e.created)
    {
        return Ok(Some((d, e.revision)));
    }
    if revision != 0 || value.is_some_and(|v| v.is_for(w.head, w.main)) {
        return Ok(None);
    }
    let builders = Box::pin(live_builders(bus)).await?;
    Ok(Box::pin(pending_legacy(bus, w, &builders))
        .await?
        .map(|d| (d, 0)))
}

/// An authorized push needs a recorded pass under its pinned recipe.
/// A missing or displaced verdict stops dispatch immediately, before the
/// scheduling path tries to diagnose outstanding work or find a builder.
pub(crate) async fn dispatch_pass(
    bus: &Bus,
    trees: &LandingTrees,
    repo: &str,
    pr: u64,
    name: &str,
    pair: (&str, &str),
    recipe: u64,
) -> Result<DispatchPass> {
    let (head, main) = pair;
    let w = Want {
        forge: None,
        repo,
        pr,
        name,
        head,
        main,
        recipe,
    };
    let (decision, value) = Box::pin(recorded_decision(bus, Some(trees), &w)).await?;
    let stopped = || Error::LandingStopped(format!("{name} protection changed at review dispatch"));
    // As in resolve, local exact and same-tree judgments take precedence.
    // Only an exact verdict can be shared via another PR or platform alias.
    let shared;
    let (source, raw, dispatch) = match decision {
        Some(VerdictState::Pass(raw)) => (w, raw, None),
        Some(_) => return Err(stopped()),
        None => {
            let rev;
            (shared, rev) = Box::pin(shared_dispatch(bus, &w, value))
                .await?
                .ok_or_else(stopped)?;
            let origin = dispatch_origin(&w, Some(&shared))?;
            if (origin.pr == pr && origin.name == name)
                || shared.repo.as_deref().is_some_and(|r| r != repo)
            {
                return Err(stopped());
            }
            let (raw, value) = Box::pin(read(bus, &origin.key(), &origin)).await?;
            if !matches!(judged(&raw, &value, &origin), Some(VerdictState::Pass(_))) {
                return Err(stopped());
            }
            (origin, raw, Some((shared.asked.id.clone(), rev)))
        }
    };
    let pass = VerdictValue::parse(&raw)
        .filter(|v| v.recipe.is_none_or(|rev| rev == recipe))
        .ok_or_else(stopped)?;
    // Same-tree reuse may select a different head/main pair. Bind its
    // actual verdict key, keeping the ordinary mirror and rerun rules.
    let key = verdict_key(repo, source.pr, source.name, &pass.head, &pass.main, recipe);
    let current = Box::pin(bus.verdict_get(&key)).await?;
    let legacy = if current.as_ref().is_some_and(|e| e.value.trim() == raw) {
        None
    } else {
        Box::pin(bus.state_get(&key)).await?
    };
    let mut rerun = None;
    if ![current.as_ref(), legacy.as_ref()]
        .into_iter()
        .flatten()
        .any(|e| e.value.trim() == raw)
    {
        // A verified rerun replaces a failure without modifying its row.
        let (_, Some(failure)) = Box::pin(read_recorded(bus, &key, &source)).await? else {
            return Err(stopped());
        };
        let failed = failure
            .id
            .filter(|_| failure.word == VerdictWord::Fail)
            .ok_or_else(stopped)?;
        let hint = store::rerun::key(repo, source.pr, &failed);
        rerun = Some(
            Box::pin(bus.verdict_get(&hint))
                .await?
                .ok_or_else(stopped)?
                .revision,
        );
    }
    let mut proof = DispatchPass {
        raw,
        key,
        dispatch,
        current: current.map(|e| e.revision),
        legacy: legacy.map(|e| e.revision),
        rerun,
        run: None,
        movement: None,
    };
    if let Some(id) = pass
        .id
        .filter(|id| hgl_ai_proto::build::check_build_id(id).is_ok())
    {
        proof.run = Some(Box::pin(bus.build_revision(&hgl_ai_proto::build::run_key(&id))).await?);
        proof.movement = Some(
            Box::pin(bus.state_last_bytes(&hgl_ai_proto::build::move_key(&id)))
                .await?
                .1,
        );
    }
    Ok(proof)
}

async fn recorded_decision(
    bus: &Bus,
    trees: Option<&LandingTrees>,
    w: &Want<'_>,
) -> Result<(Option<VerdictState>, Option<VerdictValue>)> {
    let (raw, value) = Box::pin(read(bus, &w.key(), w)).await?;
    let decision = match (judged(&raw, &value, w), trees) {
        (None, Some(trees)) => Box::pin(same_tree(bus, trees, w)).await?,
        (other, _) => other,
    };
    Ok((decision, value))
}

async fn verdict_for(
    bus: &Bus,
    requests: Requests<'_>,
    trees: Option<&LandingTrees>,
    w: &Want<'_>,
) -> Result<VerdictState> {
    Ok(try_verdict_for(bus, requests, trees, w)
        .await?
        .unwrap_or_else(|| {
            VerdictState::Missing(Some("another queue is scheduling builds".into()))
        }))
}

/// None means another queue held the platform lease. A refill must defer
/// the rest of that platform even if the lease is released mid-pass.
async fn try_verdict_for(
    bus: &Bus,
    requests: Requests<'_>,
    trees: Option<&LandingTrees>,
    w: &Want<'_>,
) -> Result<Option<VerdictState>> {
    // A release cut (the recipe that resolves this verdict declares the paths) is judged by
    // the nightly's steps, and a change that cannot be classified by none (hgl-ai#2441).
    // This is the one read of every scheduler and gate that has the landing trees; the
    // classification is marked in `trees` before any pass of the tree is chosen.
    let cut = match trees {
        Some(trees) => {
            crate::gate::release::cut_of(bus, trees, w.repo, w.head, w.main, Some(w.recipe)).await?
        }
        None => crate::gate::release::Cut::No,
    };
    // Losing the compare-and-set means another requester chose the build first.
    // Re-read its intent, including the original PR whose builder verdict we need.
    for _ in 0..16 {
        let (decision, value) = Box::pin(recorded_decision(bus, trees, w)).await?;
        if decision.is_some() {
            return Ok(decision.map(|state| crate::gate::release::judge(state, &cut)));
        }
        let Some(platform) = verdict_platform(w.name) else {
            return Ok(Some(VerdictState::Missing(Some(format!(
                "{} is not a builder platform",
                w.name
            )))));
        };
        let pair = w.pair(platform);
        // Trains and clean queues can compete for the same last slot
        // before the next heartbeat, even under separate repository leases.
        let capacity = if let Requests::Train(Some((builds, _))) | Requests::Ahead(builds, _) =
            requests
            && builds.spare_only
        {
            match Box::pin(LandLock::acquire_named(
                bus,
                &format!("lock.build.ahead.{platform}"),
                builds.sender.as_str(),
                std::time::Duration::ZERO,
            ))
            .await
            {
                Ok(lease) => Some(lease),
                Err(Error::Locked(_)) => return Ok(None),
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let result = Box::pin(resolve(
            bus,
            requests,
            w,
            &pair,
            value.filter(|v| v.is_for(w.head, w.main)),
            capacity.as_ref(),
        ))
        .await;
        if let Some(lease) = capacity {
            lease.release().await;
        }
        match result {
            Err(Error::Bus(BusError::Conflict { .. })) => continue,
            // A shared dispatch and a final summary read their own verdict: judge it as
            // the recorded one is.
            result => return result.map(|state| Some(crate::gate::release::judge(state, &cut))),
        }
    }
    Err(Error::Invalid("gate build request kept changing".into()))
}

/// Older ordinary requesters published the job and its queued summary without
/// a dispatch intent. Inspect outstanding deliveries without spending or acking
/// them. Manual/partial jobs cannot supply a gate verdict.
async fn pending_legacy(
    bus: &Bus,
    w: &Want<'_>,
    builders: &[BuilderRecord],
) -> Result<Option<Dispatch>> {
    for builder in builders
        .iter()
        .filter(|b| Some(b.platform) == verdict_platform(w.name))
    {
        let Some(first) = bus.oldest_inbox_note(&builder.inbox).await? else {
            continue;
        };
        let mut from = first.seq;
        loop {
            let (notes, last) = bus
                .read_page(std::slice::from_ref(&builder.inbox), from, 64)
                .await?;
            for item in notes {
                let n = item.note;
                if n.kind != hgl_ai_proto::Kind::Build
                    || n.repo.as_deref() != Some(w.repo)
                    || n.head.as_deref() != Some(w.head)
                    || n.base.as_deref() != Some(w.main)
                {
                    continue;
                }
                let Ok(job) = serde_json::from_str::<BuildJob>(&n.body) else {
                    continue;
                };
                let warm_key = verdict_key(w.repo, job.issue, w.name, w.head, w.main, w.recipe);
                if job.check(&n).is_err()
                    || job.verdict.as_deref().and_then(verdict_platform) != Some(builder.platform)
                    || job.verdict_key(w.recipe) != Some(warm_key)
                {
                    continue;
                }
                let Some(s) = store::run_get(bus, &job.id).await.map_err(store_err)? else {
                    continue;
                };
                if s.status.is_final()
                    || s.host != builder.label
                    || s.platform != builder.platform
                    || s.repo != w.repo
                    || s.head.as_deref() != Some(w.head)
                    || s.base.as_deref() != Some(w.main)
                    || s.recipe_rev.is_some_and(|rev| rev != w.recipe)
                {
                    continue;
                }
                return Ok(Some(Dispatch {
                    previous: Vec::new(),
                    retiring: false,
                    tree: None,
                    asked: Asked {
                        head: w.head.into(),
                        main: w.main.into(),
                        recipe: w.recipe,
                        id: job.id,
                        builder: builder.label.clone(),
                        asks: 1,
                        sdk_retried: false,
                        sdk_tag: None,
                        why: String::new(),
                    },
                    sent: true,
                    recover_send: false,
                    exhausted: false,
                    pr: Some(job.issue),
                    name: job.verdict,
                    at_ready: job.at_ready,
                    asked_ahead: false,
                    ahead_priority: false,
                    repo: Some(job.repo),
                }));
            }
            let Some(seq) = last else { break };
            from = seq + 1;
        }
    }
    Ok(None)
}

pub(crate) async fn free_builders(bus: &Bus, names: &[String]) -> Result<Vec<BuilderRecord>> {
    let live = live_builders(bus).await?;
    let mut free = Vec::new();
    for platform in names
        .iter()
        .filter_map(|name| verdict_platform(name))
        .collect::<std::collections::BTreeSet<_>>()
    {
        free.extend(spare_builders(bus, live.clone(), platform).await?);
    }
    Ok(free)
}

/// Those of `builders` that can start another job of `platform` now ([`committed`]).
async fn spare_builders(
    bus: &Bus,
    builders: Vec<BuilderRecord>,
    platform: hgl_ai_proto::build::Platform,
) -> Result<Vec<BuilderRecord>> {
    let ready = builders.into_iter().filter(BuilderRecord::ready).collect();
    let mut builders = committed(bus, ready, platform).await?;
    builders.retain(BuilderRecord::ready);
    Ok(builders)
}

/// Read deliveries without consuming them. The acknowledgement floor may
/// precede finished jobs, so callers must still check the run and its owner.
async fn outstanding(bus: &Bus, builder: &BuilderRecord) -> Result<Vec<(u64, BuildJob)>> {
    let mut jobs = Vec::new();
    let Some(first) = bus.oldest_inbox_note(&builder.inbox).await? else {
        return Ok(jobs);
    };
    let mut from = first.seq;
    loop {
        let (notes, last) = bus
            .read_page(std::slice::from_ref(&builder.inbox), from, 64)
            .await?;
        for item in notes {
            let n = item.note;
            if n.kind == hgl_ai_proto::Kind::Build
                && let Ok(job) = serde_json::from_str::<BuildJob>(&n.body)
                && job.check(&n).is_ok()
            {
                jobs.push((item.seq, job));
            }
        }
        let Some(seq) = last else { break };
        from = seq + 1;
    }
    Ok(jobs)
}

/// The builders of `platform`, `busy` counting all each has been sent and not finished.
/// Heartbeats cover running slots. Also count outstanding deliveries not started:
/// those recorded as queued, including jobs just sent in this pass, and those not yet
/// recorded.
async fn committed(
    bus: &Bus,
    builders: Vec<BuilderRecord>,
    platform: hgl_ai_proto::build::Platform,
) -> Result<Vec<BuilderRecord>> {
    request::committed(
        bus,
        builders
            .into_iter()
            .filter(|b| b.platform == platform)
            .collect(),
    )
    .await
    .map_err(store_err)
}

async fn take_over(
    bus: &Bus,
    pair: &str,
    mut taken: Dispatch,
    revision: u64,
    lock: Option<&LandLock>,
    queued: bool,
) -> Result<VerdictState> {
    // A queued low-priority delivery competes with the stop on the run,
    // even during sleep. A landing re-asks it at landing priority. If the
    // builder claimed it first, re-read and adopt the running dispatch.
    if queued && (taken.at_ready && taken.sent || taken.ahead_priority) {
        match store::cancel_queued(bus, &taken.asked.id).await {
            Ok(_)
            | Err(
                store::StoreError::Other(_) | store::StoreError::Bus(BusError::Conflict { .. }),
            ) => {}
            Err(e) => return Err(store_err(e)),
        }
    } else {
        taken.asked_ahead = false;
        // The retained delivery still has low priority if requeued.
        taken.ahead_priority = true;
        taken.at_ready = false;
        save_dispatch(bus, pair, &taken, revision, lock).await?;
    }
    // Re-read the run and dispatch before joining.
    Err(Error::Bus(BusError::Conflict {
        key: pair.into(),
        expected: revision,
    }))
}

/// Read the shared request or its legacy train slot. Only the publisher
/// in resolve can release a retirement at the returned revision.
async fn dispatch_for(
    bus: &Bus,
    w: &Want<'_>,
    pair: &str,
) -> Result<(Option<(Dispatch, hgl_ai_bus::StateEntry)>, u64)> {
    let (source, revision) = match bus.state_get(pair).await? {
        Some(entry) => {
            let revision = entry.revision;
            (Some(entry), revision)
        }
        None => (bus.state_get(&w.train_slot()).await?, 0),
    };
    let Some(entry) = source else {
        return Ok((None, revision));
    };
    let d = serde_json::from_str(&entry.value)
        .map_err(|_| Error::Invalid("unreadable gate build request".into()))?;
    Ok((Some((d, entry)), revision))
}

fn dispatch_origin<'a>(w: &Want<'a>, dispatch: Option<&'a Dispatch>) -> Result<Want<'a>> {
    let origin = Want {
        pr: dispatch.and_then(|d| d.pr).unwrap_or(w.pr),
        name: dispatch.and_then(|d| d.name.as_deref()).unwrap_or(w.name),
        ..*w
    };
    if verdict_platform(origin.name) != verdict_platform(w.name) {
        return Err(Error::Invalid("gate build request changed platform".into()));
    }
    Ok(origin)
}

async fn resolve(
    bus: &Bus,
    requests: Requests<'_>,
    w: &Want<'_>,
    pair: &str,
    mut value: Option<VerdictValue>,
    capacity: Option<&LandLock>,
) -> Result<VerdictState> {
    let (builds, lock) = requests.publisher();
    let train = matches!(requests, Requests::Train(_));
    // A coordinator look has no previous command memory. An ordinary
    // refusal is terminal for refill, including a race with dispatch.
    let inspect = matches!(requests, Requests::InspectAhead | Requests::RefillStatus(_));
    let refill = inspect || matches!(requests, Requests::Ahead(b, _) if b.spare_only);
    let (source, mut revision) = dispatch_for(bus, w, pair).await?;
    let mut dispatch = None;
    if let Some((mut d, e)) = source
        && w.current_dispatch(&d, e.created)
    {
        // The pair is shared. Before any publisher can archive a retiring
        // attempt, recheck its originating PR at this dispatch revision.
        if d.retiring
            && builds.is_some()
            && d.repo.as_deref() == Some(w.repo)
            && let Some(origin_pr) = d.pr
        {
            let Some(forge) = w.forge else {
                return Ok(VerdictState::Missing(Some(format!(
                    "waiting for PR #{origin_pr} before restoring {}",
                    d.asked.id
                ))));
            };
            if forge.open_head(w.repo, origin_pr).await?.as_deref() == Some(w.head) {
                revision = at_ready::release_retirement(bus, pair, &mut d, revision, lock).await?;
            } else if origin_pr == w.pr {
                // A stale request for the origin must defer. A different
                // PR can still replace a genuinely superseded attempt.
                return Ok(VerdictState::Missing(Some(format!(
                    "waiting for a current PR head before restoring {}",
                    d.asked.id
                ))));
            }
        }
        dispatch = Some(d);
    }
    let builders = live_builders(bus).await?;
    if value.is_none() && dispatch.is_none() && revision == 0 {
        dispatch = pending_legacy(bus, w, &builders).await?;
    }
    let origin = dispatch_origin(w, dispatch.as_ref())?;
    if origin.pr != w.pr || origin.name != w.name {
        let (raw, original) = read(bus, &origin.key(), &origin).await?;
        if let Some(result) = judged(&raw, &original, &origin) {
            return Ok(result);
        }
        value = original.filter(|v| v.is_for(w.head, w.main));
    }
    if train && dispatch.as_ref().is_some_and(|d| d.exhausted) {
        return Ok(VerdictState::NotRun(format!("asked {MAX_ASKS} times")));
    }
    let value = value.as_ref();
    let a = dispatch.as_ref().map(|d| &d.asked);
    #[cfg(all(test, feature = "integration-tests"))]
    if matches!(requests, Requests::Train(Some(_))) {
        pause_read(&WRITER_AFTER_VERDICT).await;
    }
    #[cfg(all(test, feature = "integration-tests"))]
    pause_read(&AFTER_VERDICT).await;
    let placement = Box::pin(observed_build(bus, &origin, dispatch.as_ref(), value)).await?;
    #[cfg(all(test, feature = "integration-tests"))]
    pause_read(&AFTER_PLACEMENT).await;
    let run = match &placement {
        Some(p) => store::run_get(bus, p.id)
            .await
            .map_err(store_err)?
            .filter(|s| {
                s.repo == w.repo
                    && s.head.as_deref() == Some(w.head)
                    && s.base.as_deref() == Some(w.main)
            }),
        None => None,
    };
    #[cfg(all(test, feature = "integration-tests"))]
    pause_read(&AFTER_SUMMARY).await;
    let ours = value.filter(|v| a.is_none_or(|a| v.id.as_deref() == Some(&a.id)));
    let expired = ours.is_some_and(|v| v.expired(&utc_now_stamp()));
    // A destination can register and claim this ID after the writer
    // sampled builders. Check its heartbeat before exhausting the pair.
    let missing_destination = matches!(requests, Requests::Train(Some(_)))
        && placement.as_ref().zip(run.as_ref()).is_some_and(|(p, s)| {
            p.through.is_some()
                && s.host == p.label
                && s.status == BuildStatus::Running
                && !alive(&builders, &p.label)
        });
    let builders = if missing_destination {
        live_builders(bus).await?
    } else {
        builders
    };
    if train && let Some(p) = &placement {
        // A handoff can race any of these reads, even back to the same host.
        let recheck =
            missing_destination || expired || run.as_ref().is_some_and(|s| s.host != p.label);
        if p.displaced_verdict
            || recheck
                && Box::pin(observed_build(bus, &origin, dispatch.as_ref(), value)).await?
                    != placement
        {
            return Err(Error::Bus(BusError::Conflict {
                key: pair.into(),
                expected: revision,
            }));
        }
    }
    let run = run.filter(|s| placement.as_ref().is_some_and(|p| p.label == s.host));
    let retiring = dispatch.as_ref().is_some_and(|d| d.retiring);
    let recoverable_retirement = retiring
        && dispatch.as_ref().zip(run.as_ref()).is_some_and(|(d, run)| {
            d.owned()
                .is_some_and(|a| at_ready::coordinator_run(d, &a, run))
        });
    let builds = builds.filter(|_| {
        !matches!(requests, Requests::Manual(..))
            || retiring
            || run.as_ref().is_some_and(|r| r.status.is_final())
            || !dispatch
                .as_ref()
                .is_some_and(|d| d.asked_ahead || d.ahead_priority)
    });
    let memory = builds.and_then(|b| b.asked(w));
    let mut avoid = None;
    let mut lost = None;
    let mut attempts = a.map_or(0, |a| a.asks);
    let mut sdk_retried = a.is_some_and(|a| a.sdk_retried);
    let mut sdk_tag = a.and_then(|a| a.sdk_tag.clone());
    // The keys of the steps a build that lacked an SDK selected, for its one retry.
    let mut lacked = std::collections::BTreeSet::new();
    let mut lacked_run = None;
    if let Some(p) = &placement {
        let (id, label) = (p.id, p.label.as_str());
        let moved = p.through.is_some();
        let queued = run
            .as_ref()
            .is_some_and(|s| s.status == BuildStatus::Queued);
        // The builder writes its verdict before its final run record: a caller that can
        // ask again acts on a not-run once that summary says which steps lacked what,
        // while its builder lives (hgl-ai#1690 r22). A read-only one reads it as before.
        if !retiring
            && builds.is_some()
            && ours.is_some_and(|v| v.word == VerdictWord::NotRun)
            && run.as_ref().is_some_and(|s| !s.status.is_final())
            && alive(&builders, label)
        {
            return Ok(VerdictState::Building(format!(
                "{id} on {label} did not run; waiting for its summary"
            )));
        }
        let reason = run
            .as_ref()
            .filter(|s| matches!(s.status, BuildStatus::NotRun | BuildStatus::Stopped))
            .and_then(|s| s.not_run_reason())
            .or_else(|| {
                ours.filter(|v| v.word == VerdictWord::NotRun)
                    .and_then(|v| v.reason.clone())
            });
        let refused = run
            .as_ref()
            .is_some_and(|s| matches!(s.status, BuildStatus::NotRun | BuildStatus::Stopped))
            || ours.is_some_and(|v| v.word == VerdictWord::NotRun);
        // Any PR sharing this pair can wait for the train writer to check
        // the originating PR's head. Only that writer can adopt the run.
        if retiring && !(recoverable_retirement && matches!(requests, Requests::Train(None))) {
            lost = Some(format!("{id} on {label} is retiring"));
        } else if refused {
            let reason = reason.unwrap_or_else(|| "no reason given".into());
            // The final step data, when written: a stale builder's `Running` record or an
            // absent one shows neither which steps ran nor which lacked what (r22).
            let done = run.as_ref().filter(|s| s.status.is_final());
            // Every step's, not only the first reason's: in a legacy result an
            // earlier missing tool can come first (hgl-ai#1690 r22).
            let sdk_missing: std::collections::BTreeSet<String> = done
                .into_iter()
                .flat_map(request::summary_missing_sdks)
                .chain(request::missing_sdk(&reason).map(str::to_owned))
                .collect();
            match reason.as_str() {
                // A requested stop loses one attempt, regardless of any
                // SDK information left by that attempt or a prior one.
                why if store::requested_stop(why) => {}
                // A spent retry without its final summary cannot show it lacked no SDK,
                // whatever its first reason, a cache miss included (r22).
                _ if sdk_retried && done.is_none() => {
                    return Ok(VerdictState::NotRun(reason));
                }
                // A recorded missing SDK wins over cache recovery: a cache miss
                // can come first in a legacy result (r6).
                _ if !sdk_retried && !sdk_missing.is_empty() => {
                    avoid = Some(label);
                    sdk_retried = true;
                    sdk_tag = request::missing_hgraph_tag(&reason).map(str::to_owned);
                    lacked = sdk_missing;
                    lacked_run = done.cloned();
                }
                // The retry is spent: its own missing SDK is the verdict, for every gate
                // client, whatever it remembers (hgl-ai#1690).
                _ if !sdk_missing.is_empty() => {
                    return Ok(VerdictState::NotRun(reason));
                }
                store::CARGO_CACHE_MISS => avoid = Some(label),
                reason if reason == store::ABANDONED || store::cancelled(reason) => {}
                _ if moved || train || refill || memory.as_ref().is_some_and(|a| a.id == id) => {
                    return Ok(VerdictState::NotRun(reason));
                }
                _ if builds.is_none() => {
                    return Ok(VerdictState::Missing(Some(format!("not run: {reason}"))));
                }
                _ => attempts = 0,
            }
            lost = Some(format!("{id} on {label}: {reason}"));
        } else if run.as_ref().is_none_or(|s| !s.status.is_final())
            && builders
                .iter()
                .any(|b| b.label == label && !b.power.awake())
        {
            // A sleeping builder can resume or hand off this very ID.
            // A landing must own it before waiting through the grace period.
            if let Some(d) = &dispatch
                && (d.asked_ahead || d.at_ready)
                && !matches!(requests, Requests::Manual(..))
                && builds.is_some_and(|b| !b.at_ready)
            {
                return take_over(bus, pair, d.clone(), revision, lock, queued).await;
            }
            return Ok(VerdictState::Building(format!("paused {id} on {label}")));
        } else if expired {
            lost = Some(format!("{id} on {label} ran past its bound"));
        } else if run.as_ref().is_some_and(|s| s.status.is_final()) {
            // A final verdict is published before the summary. Re-read across the race.
            let (raw, v) = read(bus, &origin.key(), &origin).await?;
            if let Some(state) = judged(&raw, &v, &origin) {
                return Ok(state);
            }
            lost = Some(format!("{id} on {label} ended without its verdict"));
        } else if moved && builds.is_none() {
            // A durable handoff precedes its replacement's first heartbeat.
            let why = run
                .as_ref()
                .and_then(|s| s.placement())
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            return Ok(VerdictState::Building(format!(
                "building {id} on {label}{why}"
            )));
        } else if !alive(&builders, label) {
            avoid = Some(label);
            lost = Some(format!("builder {label} of {id} is gone"));
        } else if run
            .as_ref()
            .is_some_and(|s| s.status == BuildStatus::Queued)
            && !keeps_queue(&builders, label)
        {
            avoid = Some(label);
            lost = Some(format!(
                "{id} is queued again with builder {label}, which takes no jobs"
            ));
        } else if let Some(d) = dispatch.as_ref() {
            // A manual gate leaves a sent Ready job alone. Before publication
            // it can finish the original dispatch with its ID and priority.
            let manual_ready = d.at_ready && matches!(requests, Requests::Manual(..));
            let builds = builds.filter(|_| !(manual_ready && d.sent));
            // A landing never waits behind a build asked at Ready (hgl-ai#1741): one not yet
            // started is cancelled and asked again as the landing's, ahead of them in the
            // builder's queue. One that has started is waited for as it is.
            // Unsent Ready intents can be adopted in place (hgl-ai#1809).
            if (d.at_ready && d.sent || d.asked_ahead || d.ahead_priority && queued)
                && builds.is_some_and(|b| !b.at_ready)
            {
                return take_over(bus, pair, d.clone(), revision, lock, queued).await;
            }
            // A running job already proves delivery.
            let unsent = !d.sent
                || d.recover_send
                    && run
                        .as_ref()
                        .is_some_and(|s| s.status == BuildStatus::Queued);
            if unsent && !moved && inspect {
                // A queued summary precedes publication. Recovery must send
                // to this particular builder, even if another has room.
                if let Requests::RefillStatus(plan) = requests {
                    let builder = builders
                        .iter()
                        .find(|b| b.label == label)
                        .expect("live builder");
                    if !plan.supports_base(builder) || !eligible_after_work(builder) {
                        return Ok(VerdictState::Missing(Some(format!(
                            "{label} cannot accept the unpublished build {id}"
                        ))));
                    }
                }
                return Ok(VerdictState::Missing(None));
            }
            if unsent
                && !moved
                && let Some(builds) = builds
            {
                let builder = builders
                    .iter()
                    .find(|b| b.label == label)
                    .expect("live builder");
                // Request landing priority when recovering a landing's intent.
                let at_ready = manual_ready || (d.at_ready || d.asked_ahead) && builds.at_ready;
                let mut d = d.clone();
                let took_over = d.at_ready && !at_ready;
                d.at_ready &= at_ready;
                d.repo.get_or_insert_with(|| w.repo.into());
                d.pr.get_or_insert(w.pr);
                d.name.get_or_insert_with(|| w.name.into());
                // A landing takes the pair over before it sends: a look of the at-Ready
                // rule (hgl-ai#1809) that finds the job queued never finds the marker
                // still at Ready, so it never cancels a landing's job.
                let mut revision = revision;
                if took_over {
                    revision = save_dispatch(bus, pair, &d, revision, lock).await?;
                }
                if !builds
                    .dispatch(bus, &origin, requests, builder, &d.asked, true, at_ready)
                    .await?
                {
                    return Ok(VerdictState::Missing(Some(format!(
                        "waiting for a free slot on {label}"
                    ))));
                }
                // Recovery may have found the original delivery or lost the
                // publish race to it. Only clear the priority marker when the
                // retained job actually has landing priority.
                if d.ahead_priority
                    && !at_ready
                    && let Some(delivery) = bus
                        .retained_note(Some(&builder.inbox), 1, &d.asked.message_id())
                        .await?
                {
                    let job: BuildJob = serde_json::from_str(&delivery.note.body)
                        .map_err(|_| crate::invalid("unreadable gate build delivery"))?;
                    if job.id != id {
                        return Err(crate::invalid("gate build delivery changed ID"));
                    }
                    d.ahead_priority = job.at_ready;
                }
                d.sent = true;
                d.recover_send = false;
                save_dispatch(bus, pair, &d, revision, lock).await?;
                return Ok(VerdictState::Building(d.asked.report()));
            }
            if let Some(builds) = builds {
                if revision == 0 {
                    // Promote a legacy request before attaching. Its original PR
                    // remains the source of the builder-authored verdict.
                    let promoted = Dispatch {
                        previous: d.previous.clone(),
                        retiring: d.retiring,
                        tree: d.tree.clone(),
                        asked: d.asked.clone(),
                        sent: true,
                        recover_send: false,
                        exhausted: false,
                        pr: Some(origin.pr),
                        name: Some(origin.name.into()),
                        at_ready: d.at_ready,
                        asked_ahead: d.asked_ahead,
                        ahead_priority: d.ahead_priority,
                        repo: Some(origin.repo.into()),
                    };
                    save_dispatch(bus, pair, &promoted, 0, lock).await?;
                }
                builds
                    .asked
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(w.slot(), d.asked.clone());
            }
            let why = if moved {
                run.as_ref()
                    .and_then(|s| s.placement())
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default()
            } else if d.asked.builder == label {
                d.asked.because()
            } else {
                String::new()
            };
            return Ok(VerdictState::Building(format!(
                "asked {id} of {label}{why}"
            )));
        } else {
            return Ok(VerdictState::Building(format!("building {id} on {label}")));
        }
    } else if let Some(v) = value.filter(|v| v.word == VerdictWord::NotRun) {
        let reason = v.reason.as_deref().unwrap_or("no reason given");
        if train || refill {
            return Ok(VerdictState::NotRun(reason.into()));
        }
    }
    // A fresh coordinator shares the last dispatch's budget. In particular,
    // alternating cache misses must not start a new budget on every look.
    let count_attempts = train || refill || memory.is_some();
    if attempts >= MAX_ASKS && count_attempts {
        // Refuse a peer while the origin is away. Its head can still
        // return before the stop commits, so keep the shared attempt live.
        if lock.is_some()
            && !recoverable_retirement
            && let Some(d) = &mut dispatch
        {
            d.exhausted = true;
            save_dispatch(bus, pair, d, revision, lock).await?;
        }
        return Ok(VerdictState::NotRun(format!(
            "asked {attempts} times; {}",
            lost.unwrap_or_default()
        )));
    }
    let builds = match (builds, requests) {
        (Some(b), _) | (None, Requests::RefillStatus(b)) => b,
        _ => return Ok(VerdictState::Missing(lost)),
    };
    let platform = verdict_platform(w.name).expect("validated platform");
    let mut live: Vec<_> = builders
        .into_iter()
        .filter(|b| Some(b.label.as_str()) != avoid)
        .filter(|b| builds.supports_base(b))
        .collect();
    if matches!(requests, Requests::RefillStatus(_)) {
        // Would any builder be eligible once its current work finishes?
        live.retain(eligible_after_work);
    } else {
        // A burst of requests lands between heartbeats (hgl-ai#1928).
        live = Box::pin(committed(bus, live, platform)).await?;
    }
    if capacity.is_some() {
        live.retain(BuilderRecord::ready);
        if live.is_empty() {
            return Ok(VerdictState::Missing(Some(format!(
                "no free {platform} builder slot"
            ))));
        }
    }
    let slot = hgl_ai_proto::build::ChangeSlot::of(w.repo, w.pr, w.head);
    let id = new_build_id();
    // The keys the builder's own plan of this gate build may need (hgl-ai#1690).
    let recipe = store::recipe_get(bus, w.repo, Some(w.recipe))
        .await
        .map_err(store_err)?;
    let mut needs = match &recipe {
        Some(stored) => request::sdk_needs(&stored.recipe, platform, &builds.job(w, &id)?),
        None => Default::default(),
    };
    if let Some(tag) = &sdk_tag {
        lacked.insert("hgraph-sdks".into());
        live.retain(|b| request::serves_hgraph_tag(b, tag));
    }
    let lacked_any = !lacked.is_empty();
    let live = if lacked.is_empty() {
        live
    } else {
        // A retry goes only to a builder that advertises every key of the steps the
        // build selected (r22): its builder compared the paths. Without its final
        // summary, every key the job may need: a builder that serves any selection.
        match (&recipe, &lacked_run) {
            (Some(stored), Some(done)) if !done.steps.is_empty() => {
                lacked.extend(request::summary_sdk_needs(&stored.recipe, done));
            }
            _ => lacked.extend(needs.all()),
        }
        needs = request::retry_needs(&needs, &lacked);
        live.into_iter()
            .filter(|b| request::serves(b, &needs.hard) == Some(true))
            .collect()
    };
    let chosen = match request::choose_serving(&live, platform, None, Some(&slot), &needs) {
        Ok(chosen) => chosen,
        Err(why) => {
            return Ok(VerdictState::Missing(Some(match lost {
                Some(l) => format!("{l}; {why}"),
                None => why,
            })));
        }
    };
    let Some(builder) = chosen else {
        let why = if let Some(tag) = &sdk_tag {
            format!("no other live {platform} builder can serve sdk:hgraph-sdks tag {tag}")
        } else if lacked_any {
            format!(
                "no other live {platform} builder advertises sdk:{}",
                needs
                    .hard
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", sdk:")
            )
        } else {
            format!("no live {platform} builder is registered")
        };
        return Ok(VerdictState::Missing(Some(match lost {
            Some(l) => format!("{l}; {why}"),
            None => why,
        })));
    };
    if matches!(requests, Requests::RefillStatus(_)) {
        return Ok(VerdictState::Missing(None));
    }
    if let Some(capacity) = capacity {
        capacity.confirm("ahead build slot").await?;
    }
    let why = request::why(&live, &builder, None, Some(&slot));
    let a = Asked {
        head: w.head.into(),
        main: w.main.into(),
        recipe: w.recipe,
        id,
        builder: builder.label.clone(),
        asks: if count_attempts { attempts + 1 } else { 1 },
        sdk_retried,
        sdk_tag,
        why,
    };
    let mut d = Dispatch {
        retiring: false,
        previous: match &dispatch {
            Some(old) => old.outstanding(bus).await,
            None => Vec::new(),
        },
        asked: a.clone(),
        tree: match requests {
            Requests::Manual(_, _, tree) => Some(tree.into()),
            _ => None,
        },
        pr: Some(w.pr),
        name: Some(w.name.into()),
        sent: false,
        recover_send: false,
        exhausted: false,
        at_ready: builds.at_ready && !matches!(requests, Requests::Ahead(..)),
        asked_ahead: matches!(requests, Requests::Ahead(..)),
        ahead_priority: matches!(requests, Requests::Ahead(..)),
        repo: Some(w.repo.into()),
    };
    let revision = save_dispatch(bus, pair, &d, revision, lock).await?;
    builds
        .dispatch(bus, w, requests, &builder, &a, false, builds.at_ready)
        .await?;
    d.sent = true;
    save_dispatch(bus, pair, &d, revision, lock).await?;
    builds
        .asked
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(w.slot(), a.clone());
    let msg = a.report();
    Ok(VerdictState::Building(match lost {
        Some(l) => format!("{l}; {msg}"),
        None => msg,
    }))
}

async fn save_dispatch(
    bus: &Bus,
    key: &str,
    d: &Dispatch,
    revision: u64,
    lock: Option<&LandLock>,
) -> Result<u64> {
    confirm_dispatch(bus, lock).await?;
    // Pre-retirement writers require a boolean "sent". Fail closed on
    // protected pairs so they cannot adopt a retiring ID or erase history.
    let mut value = serde_json::to_value(d).expect("dispatch encodes");
    if d.retiring || !d.previous.is_empty() {
        value["fenced_sent"] = value["sent"].take();
        value.as_object_mut().unwrap().remove("sent");
    }
    Ok(bus.state_update(key, &value.to_string(), revision).await?)
}

/// `hgl-ai build gate`: every local build verdict `repo#pr` needs, for its head on the
/// present `main`, asking for those neither judged nor being built (as `gh land` does).
/// Returns the head, `main` and each verdict.
///
/// With `expect`, a pull request whose head is another asks for nothing (PC-1).
pub async fn gate<G: crate::exec::Gh>(
    gh: &G,
    s: &crate::Settings,
    bus: &Bus,
    builds: &GateBuilds,
    repo: &str,
    pr: u64,
    expect: Option<&str>,
) -> Result<(String, String, Vec<(String, VerdictState)>)> {
    let rules = s.gate_rules(repo);
    if rules.verdicts.is_empty() {
        return Err(Error::Invalid(format!(
            "{repo} names no local build verdicts ([github.gate.{repo}] verdicts)"
        )));
    }
    // Manual and Ready publishers share admission from reading the pins
    // through delivery. A lost lease prevents an old intent from sending.
    let lock = if builds.at_ready && s.gate_ahead(repo) {
        Some(
            LandLock::acquire_named(
                bus,
                &format!("lock.gate.ahead.{repo}"),
                builds.sender.as_str(),
                std::time::Duration::ZERO,
            )
            .await?,
        )
    } else {
        None
    };
    let result = async {
        use crate::forge::Forge as _;
        let forge = crate::forge::for_repo(gh, s, repo)?;
        let p = forge.fetch_pr(repo, pr).await?;
        if p.merged || p.state != "open" {
            return Err(Error::Invalid(format!("{repo} #{pr} is not open")));
        }
        if let Some(head) = expect
            && p.head != head
        {
            return Err(Error::Invalid(format!(
                "{repo} #{pr} is at {}, not {}",
                crate::short(&p.head),
                crate::short(head)
            )));
        }
        let main = crate::gate::main_head(gh, s, repo).await?;
        let mut out = Vec::new();
        let trees = LandingTrees::for_repo(s, repo, gh.git_read_token());
        // A release cut is gated on the nightly's steps whatever the exemption (hgl-ai#2441).
        if crate::gate::skip_local_verdicts(gh, s, repo, &main, &p.head, &rules.verdicts_skip_paths)
            .await?
            && !crate::gate::release::precedes_exemption(
                Some(bus),
                &trees,
                repo,
                &p.head,
                &main,
                None,
            )
            .await
        {
            return Ok((p.head, main, out));
        }
        if let Some(lock) = &lock {
            let request = ahead::Replacement::new(bus, repo, builds, lock, rules.verdicts).await?;
            if ahead::defer_ready(bus, repo, pr, &p.head, s.train_allowed(repo)).await? {
                builds
                    .deferred
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                return Ok((p.head, main, out));
            }
            let states = Box::pin(request.ready(&forge, &trees, pr, &p.head, &main)).await?;
            return Ok((p.head, main, states));
        }
        for name in rules.verdicts {
            let st = verdict_state_checked(
                Some(bus),
                Requests::Landing(Some(builds)),
                Some(&trees),
                Some(&forge),
                repo,
                pr,
                &name,
                &p.head,
                &main,
            )
            .await?;
            out.push((name, st));
        }
        Ok((p.head, main, out))
    }
    .await;
    if let Some(lock) = lock {
        lock.release().await;
    }
    result
}

#[cfg(all(test, feature = "integration-tests"))]
mod live_tests {
    use super::*;

    /// Both the landing gate and the ahead queue see the same PR and tree after
    /// B2 lands. A pass against B1 only covers B2 if the plan ignores its base.
    #[tokio::test]
    async fn same_tree_reuse_respects_the_recipe_base_at_landing_and_ahead() {
        let hub = crate::live_tests::hub().unwrap();
        let bus = crate::live_tests::bus(&hub).await;
        let (head, b1, b2, tree) = (
            "1".repeat(40),
            "2".repeat(40),
            "3".repeat(40),
            "4".repeat(40),
        );
        let trees = LandingTrees::local(String::new());
        trees.remember(&head, &b2, Some(tree.clone()));
        let guard = "repo = 'demo'\n[[step]]\nname = 'guard'\nrun = 'true'\n";
        let marked = format!("{guard}env = {{ HGL_AI_REQUIRES_BASE = '1' }}\n");
        // Withdrawing a predecessor can leave the tree unchanged while adding
        // its area to the v3 diff against the new base (hgl-ai#2561).
        for (text, reusable) in [
            (guard, true),
            (marked.as_str(), false),
            (include_str!("../../../recipes/hgl-ai.toml"), false),
        ] {
            let (repo, recipe) = store::recipe_put(&bus, text, None).await.unwrap();
            let want = Want {
                forge: None,
                repo: &repo,
                pr: 7,
                name: "linux",
                head: &head,
                main: &b2,
                recipe,
            };
            let key = Want { main: &b1, ..want }.key();
            let pass = format!("{head} {b1} pass build1 lab1 r{recipe} tree={tree}");
            bus.verdict_put(&key, &pass).await.unwrap();
            let expected = reusable.then_some(VerdictState::Pass(pass));
            assert_eq!(same_tree(&bus, &trees, &want).await.unwrap(), expected);
            let ahead = tree_verdicts(&bus, &trees, &want, true).await.unwrap();
            assert_eq!(reuse(&ahead, &tree), expected);
            // A different head with the same base and tree can reuse either plan.
            let other = "5".repeat(40);
            let same_base = Want {
                head: &other,
                main: &b1,
                ..want
            };
            trees.remember(&other, &b1, Some(tree.clone()));
            assert!(matches!(
                same_tree(&bus, &trees, &same_base).await.unwrap(),
                Some(VerdictState::Pass(_))
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judged_value(main: char, word: &str, tree: char) -> (String, VerdictValue) {
        let raw = format!(
            "{} {} {word} build1 lab1 r2 tree={}",
            "1".repeat(40),
            main.to_string().repeat(40),
            tree.to_string().repeat(40)
        );
        let v = VerdictValue::parse(&raw).unwrap();
        (raw, v)
    }

    /// hgl-ai#2441: a release cut does not reuse a reduced pass of its tree.
    #[test]
    fn a_release_cut_reuses_only_a_pass_with_the_release_scope() {
        let t = "7".repeat(40);
        let reduced = judged_value('2', "pass", '7');
        let mut release = judged_value('3', "pass", '7');
        release.1.release = true;
        let fail = judged_value('4', "fail", '7');
        let mut found = vec![reduced.clone(), release.clone()];
        only_release_passes(&mut found);
        assert_eq!(found, [release.clone()]);
        assert_eq!(
            reuse(&found, &t),
            Some(VerdictState::Pass(release.0.clone()))
        );
        let mut only_reduced = vec![reduced];
        only_release_passes(&mut only_reduced);
        assert_eq!(reuse(&only_reduced, &t), None);
        let mut contradicted = vec![release, fail.clone()];
        only_release_passes(&mut contradicted);
        assert_eq!(reuse(&contradicted, &t), None);
    }

    /// hgl-ai#2441: each classification keeps the passes it accepts, and every fail.
    #[test]
    fn each_classification_keeps_the_passes_it_accepts() {
        use crate::gate::release::Cut;
        let reduced = judged_value('2', "pass", '7');
        let mut release = judged_value('3', "pass", '7');
        release.1.release = true;
        let fail = judged_value('4', "fail", '7');
        let all = vec![reduced.clone(), release.clone(), fail.clone()];
        for (cut, kept) in [
            (Cut::No, all.clone()),
            (Cut::Yes, vec![release, fail.clone()]),
            (Cut::Unknown("no Git".into()), vec![fail]),
        ] {
            let mut found = all.clone();
            passes_held(&mut found, &cut);
            assert_eq!(found, kept, "{cut:?}");
        }
    }

    /// hgl-ai#600: a pass of the tree that would land is reused; another tree's is not;
    /// a fail of the same tree refuses reuse.
    #[test]
    fn only_an_uncontradicted_pass_of_the_same_tree_is_reused() {
        let t = "7".repeat(40);
        let pass = judged_value('2', "pass", '7');
        let other = judged_value('3', "pass", '8');
        assert_eq!(
            reuse(&[other.clone(), pass.clone()], &t),
            Some(VerdictState::Pass(pass.0.clone()))
        );
        assert_eq!(reuse(std::slice::from_ref(&other), &t), None);
        let fail = judged_value('4', "fail", '7');
        assert_eq!(reuse(&[pass.clone(), fail.clone()], &t), None);
        assert_eq!(reuse(&[fail], &t), None);
    }

    #[test]
    fn gate_jobs_fail_fast() {
        let builds = GateBuilds::new(Seat::new("controller").unwrap(), "test");
        let (head, main) = ("1".repeat(40), "2".repeat(40));
        let w = Want {
            forge: None,
            repo: "demo",
            pr: 7,
            name: "linux",
            head: &head,
            main: &main,
            recipe: 3,
        };
        let job = builds.job(&w, "20261204-180000-abcdef").unwrap();
        assert!(!job.keep_going);
        assert!(job.steps.is_none());
        assert_eq!(job.verdict.as_deref(), Some("linux"));
        assert_eq!(job.base.as_deref(), Some(main.as_str()));
    }

    /// hgl-ai#1898: a Forgejo repository's landing-tree reader carries its profile header
    /// (never GitHub's token), refuses reads when its token cannot be read, and skips the
    /// remote header when reading from a projected local repository.
    #[test]
    fn landing_trees_selects_credential_for_repo_and_local_projection() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = crate::testutil::settings();
        crate::testutil::on_forgejo(&mut s, "demo", dir.path());

        let header = crate::forge::git_read_header(&s, "demo").unwrap();
        let remote = LandingTrees::for_repo(&s, "demo", Some("gh-fleet-token"));
        assert_eq!(remote.url, s.clone_url_for("demo"));
        assert_eq!(
            remote.auth,
            Some(crate::forge::FetchAuth::Header(header.clone()))
        );

        let projected = LandingTrees::for_repo_or_local(
            &s,
            "demo",
            Some("gh-fleet-token"),
            Some("/local/proj"),
        );
        assert_eq!(projected.url, "/local/proj");
        assert_eq!(projected.auth, Some(crate::forge::FetchAuth::Github(None)));

        let fallback = LandingTrees::for_repo_or_local(&s, "demo", Some("gh-fleet-token"), None);
        assert_eq!(fallback.url, s.clone_url_for("demo"));
        assert_eq!(fallback.auth, Some(crate::forge::FetchAuth::Header(header)));

        // Unreadable Forgejo token file: auth is None rather than falling back to GitHub's token.
        let mut broken = s.clone();
        broken.repo_credentials.get_mut("demo").unwrap().token_file =
            Some(dir.path().join("missing.token"));
        let unreadable = LandingTrees::for_repo(&broken, "demo", Some("gh-fleet-token"));
        assert_eq!(unreadable.auth, None);

        // Forgejo SSH remotes use SSH transport credentials: no HTTP header and no GitHub token.
        for ssh_url in [
            "ssh://git@forge.example.test/acme/demo.git",
            "git@forge.example.test:acme/demo.git",
        ] {
            let mut ssh = s.clone();
            ssh.resolved_repos.get_mut("demo").unwrap().clone_url = ssh_url.into();
            let trees = LandingTrees::for_repo(&ssh, "demo", Some("gh-fleet-token"));
            assert_eq!(trees.url, ssh_url);
            assert_eq!(trees.auth, Some(crate::forge::FetchAuth::Github(None)));
        }

        // GitHub repository without its own profile credential uses the fleet token.
        let github = LandingTrees::for_repo(&s, "hgl-ai", Some("gh-fleet-token"));
        assert_eq!(github.url, s.clone_url_for("hgl-ai"));
        assert_eq!(
            github.auth,
            Some(crate::forge::FetchAuth::Github(Some(
                "gh-fleet-token".into()
            )))
        );

        // GitHub repository with its own profile credential uses that token, not the fleet token.
        let own_path = dir.path().join("hgl-ai.token");
        std::fs::write(&own_path, "gh-profile-token\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&own_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut own = s.clone();
        own.repo_credentials.insert(
            "hgl-ai".into(),
            crate::forge::RoleCredential {
                role: Some("coordinator".into()),
                token_file: Some(own_path),
                landing_token_file: None,
            },
        );
        let github_own = LandingTrees::for_repo(&own, "hgl-ai", Some("gh-fleet-token"));
        assert_eq!(
            github_own.auth,
            Some(crate::forge::FetchAuth::Github(Some(
                "gh-profile-token".into()
            )))
        );
    }
}
