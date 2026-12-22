//! Recipes, run summaries, verdicts and build receipts on the hub.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::build::{
    BUILD_COMPLETION_VERSION, BuildCompletion, BuildJob, BuildStatus, CompletionProvenance,
    RunRecord, Summary, TRAIN_BUILD_PREFIX, VerdictValue, VerdictWord, check_repo,
    completion_delivery_key, completion_digest, recipe_key, run_key, train_build_prefix,
    verdict_prefix,
};
use hgl_ai_proto::{Kind, Note, Seat};

use crate::recipe::{Recipe, RecipeError};
use crate::summary::bounded;

pub mod rerun;

/// Run summaries kept on the hub (BUILD-7); the oldest go first.
pub const RUN_RETENTION: usize = 1000;
/// Largest receipt body; a larger summary is sent bounded.
const RECEIPT_LIMIT: usize = 512 << 10;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Bus(#[from] BusError),
    #[error(transparent)]
    Recipe(#[from] RecipeError),
    #[error("{0}")]
    Other(String),
}

/// A recipe as stored: its text (comments kept), parsed, and its revision.
#[derive(Debug, Clone)]
pub struct Stored {
    pub key: String,
    pub text: String,
    pub recipe: Recipe,
    pub revision: u64,
    pub created: i64,
}

/// Explain an unavailable active or pinned recipe.
pub fn missing_recipe(repo: &str, rev: Option<u64>) -> String {
    match rev {
        Some(r) => format!("no imported recipe for {repo} at revision {r}"),
        None => format!("no recipe for {repo} on the hub; `hgl-ai build recipe import FILE`"),
    }
}

const REVIEW_PREFIX: &str = "review-recipe.";

fn review_recipe_key(repo: &str) -> String {
    format!("{REVIEW_PREFIX}{repo}")
}

/// Without a revision, only the active recipe is eligible. Explicit revisions
/// identify one import in the bucket, including a review-only import.
pub async fn recipe_get(
    bus: &Bus,
    repo: &str,
    rev: Option<u64>,
) -> Result<Option<Stored>, StoreError> {
    let mut key = recipe_key(repo);
    let e = match rev {
        None => bus.build_get(&key).await?,
        Some(r) => match bus.build_get_revision(&key, r).await? {
            Some(e) => Some(e),
            None => {
                key = review_recipe_key(repo);
                bus.build_get_revision(&key, r).await?
            }
        },
    };
    let Some(e) = e else { return Ok(None) };
    let text =
        String::from_utf8(e.value).map_err(|_| StoreError::Other(format!("{key} is not UTF-8")))?;
    let recipe = Recipe::parse(&text)?;
    Ok(Some(Stored {
        key,
        text,
        recipe,
        revision: e.revision,
        created: e.created,
    }))
}

/// Validate and store `text` as the recipe of the repository it names (or `repo`, which
/// must agree). Returns the repository and the new revision.
pub async fn recipe_put(
    bus: &Bus,
    text: &str,
    repo: Option<&str>,
) -> Result<(String, u64), StoreError> {
    recipe_import(bus, text, repo, None).await
}

/// First line of a stored review recipe: the seat that imported it (hgl-ai#866). The
/// revision and its recorded importer are one hub write, so they cannot disagree.
const IMPORTED_BY: &str = "# imported-by: ";
/// An optional suffix on the importer line, which the store always writes itself.
const SOURCE_REPO: &str = " source-repo: ";
/// Second line of a review recipe read from a commit: its full head (hgl-ai#1550).
const HEAD: &str = "# head: ";
/// The line after the head when the import named its pull request.
const PR: &str = "# pr: ";

/// The seat recorded in a stored review recipe, if its first line names one.
pub fn imported_by(text: &str) -> Option<&str> {
    review_importer_record(text).map(|(seat, _)| seat)
}

fn review_importer_record(text: &str) -> Option<(&str, Option<&str>)> {
    let record = text.lines().next()?.strip_prefix(IMPORTED_BY)?;
    let (seat, source_repo) = match record.split_once(SOURCE_REPO) {
        Some((seat, repo)) => {
            check_repo(repo).ok()?;
            (seat, Some(repo))
        }
        None => (record, None),
    };
    Seat::new(seat).ok()?;
    Some((seat, source_repo))
}

/// The full head a stored review recipe was read from, if its record names one.
pub fn review_head(text: &str) -> Option<&str> {
    imported_by(text)?;
    let head = text.lines().nth(1)?.strip_prefix(HEAD)?;
    hgl_ai_proto::check_head(head).is_ok().then_some(head)
}

/// The pull request a stored review recipe was staged from, if its record names one.
pub fn review_pr(text: &str) -> Option<u64> {
    review_head(text)?;
    let pr = text.lines().nth(2)?.strip_prefix(PR)?;
    (!pr.starts_with('0')).then(|| pr.parse().ok()).flatten()
}

impl Stored {
    /// The importing seat of a review revision. An active recipe records none, so a file
    /// that starts with the marker never claims one.
    pub fn imported_by(&self) -> Option<&str> {
        self.is_review().then(|| imported_by(&self.text)).flatten()
    }

    /// The full head a review revision was read from.
    pub fn head(&self) -> Option<&str> {
        self.is_review().then(|| review_head(&self.text)).flatten()
    }

    /// The pull request a review revision was staged from.
    pub fn pr(&self) -> Option<u64> {
        self.is_review().then(|| review_pr(&self.text)).flatten()
    }

    /// The repository of a pull request staged from outside the recipe's repository.
    pub fn source_repo(&self) -> Option<&str> {
        self.pr()?;
        review_importer_record(&self.text)?.1
    }

    fn is_review(&self) -> bool {
        self.key.starts_with(REVIEW_PREFIX)
    }
}

/// Where a review recipe was read: the full commit ID, its pull request when named,
/// and the pull request's repository when it differs from the recipe's repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewSource<'a> {
    pub head: &'a str,
    pub pr: Option<u64>,
    pub source_repo: Option<&'a str>,
}

/// The text a review import stores: the importing seat and its source, then the recipe
/// without a leading byte-order mark or an earlier record (an exported review recipe
/// imported again).
fn review_blob(text: &str, seat: &Seat, source: Option<ReviewSource<'_>>) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut body = text;
    if imported_by(text).is_some() {
        body = body.split_once('\n').map_or("", |(_, rest)| rest);
        for marker in [HEAD, PR] {
            if body.starts_with(marker) {
                body = body.split_once('\n').map_or("", |(_, rest)| rest);
            }
        }
    }
    let mut record = format!("{IMPORTED_BY}{}", seat.as_str());
    if let Some(repo) = source.and_then(|source| source.source_repo) {
        let _ = write!(record, "{SOURCE_REPO}{repo}");
    }
    record.push('\n');
    if let Some(source) = source {
        let _ = writeln!(record, "{HEAD}{}", source.head);
        if let Some(pr) = source.pr {
            let _ = writeln!(record, "{PR}{pr}");
        }
    }
    record + body
}

/// A review import (`review` names the importing seat) is addressable by revision
/// without replacing the gate recipe. A review blob is validated as the exact text that
/// is stored.
pub async fn recipe_import(
    bus: &Bus,
    text: &str,
    repo: Option<&str>,
    review: Option<&Seat>,
) -> Result<(String, u64), StoreError> {
    import(bus, text, repo, review.map(|seat| (seat, None))).await
}

/// Stage `text` as a review revision that records `seat` and the commit (and pull
/// request) it was read from (hgl-ai#1550).
pub async fn review_import(
    bus: &Bus,
    text: &str,
    repo: &str,
    seat: &Seat,
    source: ReviewSource<'_>,
) -> Result<(String, u64), StoreError> {
    if hgl_ai_proto::check_head(source.head).is_err()
        || source.pr == Some(0)
        || source
            .source_repo
            .is_some_and(|repo| source.pr.is_none() || check_repo(repo).is_err())
    {
        return Err(StoreError::Other("invalid review recipe source".into()));
    }
    import(bus, text, Some(repo), Some((seat, Some(source)))).await
}

async fn import(
    bus: &Bus,
    text: &str,
    repo: Option<&str>,
    review: Option<(&Seat, Option<ReviewSource<'_>>)>,
) -> Result<(String, u64), StoreError> {
    let blob = review.map(|(seat, source)| review_blob(text, seat, source));
    let r = Recipe::parse(blob.as_deref().unwrap_or(text)).map_err(|e| {
        if review.is_some() {
            // TOML errors can contain entire lines from the proposed recipe.
            StoreError::Other(
                "invalid review recipe; check TOML syntax and step definitions".into(),
            )
        } else {
            StoreError::Recipe(e)
        }
    })?;
    if review.is_some() && hgl_ai_proto::build::check_repo(&r.repo).is_err() {
        return Err(StoreError::Other("invalid review recipe repository".into()));
    }
    if let Some(want) = repo
        && want != r.repo
    {
        return Err(StoreError::Other(format!(
            "the recipe is for {}, not {want}",
            r.repo
        )));
    }
    let rev = match blob {
        Some(blob) => {
            bus.build_put(&review_recipe_key(&r.repo), blob.as_bytes())
                .await?
        }
        None => bus.build_put(&recipe_key(&r.repo), text.as_bytes()).await?,
    };
    Ok((r.repo, rev))
}

/// Revisions of a recipe kept on the hub: (revision, unix time).
pub async fn recipe_history(bus: &Bus, repo: &str) -> Result<Vec<(u64, i64)>, StoreError> {
    Ok(bus
        .build_history(&recipe_key(repo))
        .await?
        .into_iter()
        .map(|e| (e.revision, e.created))
        .collect())
}

pub const RESTARTED: &str = "owner restarted";
pub const STALE: &str = "owner confirmed the build is gone";

pub fn active(status: BuildStatus) -> bool {
    matches!(status, BuildStatus::Running | BuildStatus::Paused)
}

pub fn is_orphan_stop(run: &Summary) -> bool {
    run.status == BuildStatus::Stopped && matches!(run.reason.as_deref(), Some(RESTARTED | STALE))
}

pub const ABANDONED: &str = "abandoned after builder restart";
pub const CANCELLED: &str = "cancelled while queued";
pub const SUPERSEDED: &str = "cancelled while queued by coordinator: left the projected stack";
pub const CLOSED: &str = "cancelled while queued by coordinator: pull request landed or closed";
pub const LOST: &str = "cancelled while queued by coordinator: builder unavailable or job expired";

pub fn cancelled(reason: &str) -> bool {
    matches!(reason, CANCELLED | SUPERSEDED | CLOSED | LOST)
}

pub enum QueueOrigin {
    Dispatch,
    Requeue(String),
    /// The oldest retained queue write, with no preceding start in history.
    LowerBound(String),
}

impl QueueOrigin {
    pub fn stamp<'a>(&'a self, dispatched: &'a str) -> &'a str {
        match self {
            Self::Dispatch => dispatched,
            Self::Requeue(at) | Self::LowerBound(at) => at,
        }
    }
}

/// Queue origin at the observed revision. Older builders stamped first intake
/// late and kept the previous execution start on shutdown. Only a transition
/// back to queued resets the dispatch clock, never rank updates or handoffs.
pub fn queue_origin(revision: u64, history: &[hgl_ai_bus::BuildEntry]) -> Option<QueueOrigin> {
    #[derive(serde::Deserialize)]
    struct State {
        status: BuildStatus,
        reason: Option<String>,
        rolled_back_claim: Option<u64>,
        claim_base: Option<u64>,
    }
    let mut entries = history
        .iter()
        .rev()
        .skip_while(|e| e.revision > revision)
        .peekable();
    if entries.peek()?.revision != revision {
        return None;
    }
    let mut since = None;
    let mut truncated = history.len() >= hgl_ai_bus::BUILD_HISTORY as usize;
    let mut retry = false;
    let mut rollback = None;
    let mut copies: Option<(u64, &[u8])> = None;
    for entry in entries {
        // Releasing retirement fences a delayed stop by copying the run
        // verbatim. Only follow adjacent copies of the exact rolled-back
        // claim, never progress, a new claim or an unmarked legacy row.
        if let Some((base, bytes)) = copies
            && entry.revision > base
            && entry.value == bytes
        {
            continue;
        }
        copies = None;
        let state: State = serde_json::from_slice(&entry.value).ok()?;
        if state.status == BuildStatus::Running && rollback.take() == Some(entry.revision) {
            copies = state.claim_base.map(|base| (base, entry.value.as_slice()));
            continue;
        }
        if state.status != BuildStatus::Queued {
            truncated = false;
            retry = true;
            break;
        }
        rollback = state.rolled_back_claim;
        retry |= state.reason.as_deref() == Some(SHUTDOWN_REQUEUE);
        since = Some(entry.created);
    }
    let since = since?;
    if !truncated && !retry {
        return Some(QueueOrigin::Dispatch);
    }
    let at = hgl_ai_proto::utc_stamp(chrono::DateTime::from_timestamp(since, 0)?);
    Some(if truncated {
        QueueOrigin::LowerBound(at)
    } else {
        QueueOrigin::Requeue(at)
    })
}

/// The queued run revision written when a builder stops an unfinished job on shutdown.
pub const SHUTDOWN_REQUEUE: &str = "stopped by the builder's shutdown; the job is queued again";
pub const CARGO_CACHE_MISS: &str =
    "offline builder Cargo cache cannot satisfy the dependency fetch";

pub fn recorded_refusal(run: &Summary) -> Option<&str> {
    let reason = run.reason.as_deref()?;
    (is_orphan_stop(run)
        || run.status == BuildStatus::NotRun
            && (cancelled(reason) || matches!(reason, ABANDONED | RESTARTED | STALE)))
    .then_some(reason)
}

pub async fn run_update(bus: &Bus, s: &Summary, revision: u64) -> Result<(), StoreError> {
    let bytes = serde_json::to_vec(&bounded(s)).map_err(|e| StoreError::Other(e.to_string()))?;
    bus.build_update(&run_key(&s.id), &bytes, revision).await?;
    Ok(())
}

/// Claim a run at the observed revision, including an absent or deleted run.
pub async fn run_update_revision(bus: &Bus, s: &Summary, revision: u64) -> Result<u64, StoreError> {
    let bytes = serde_json::to_vec(&bounded(s)).map_err(|e| StoreError::Other(e.to_string()))?;
    Ok(bus
        .build_update_revision(&run_key(&s.id), &bytes, revision)
        .await?)
}

/// Undo a provisional Running CAS before execution. The CAS and rollback
/// marker use the latest revision, including a retirement fence on replay.
pub async fn rollback_claim(
    bus: &Bus,
    queued: &Summary,
    claimed: u64,
    seq: u64,
) -> Result<(), StoreError> {
    #[derive(serde::Serialize)]
    struct Rollback {
        #[serde(flatten)]
        live: LiveRun,
        rolled_back_claim: u64,
    }
    let bytes = serde_json::to_vec(&Rollback {
        live: LiveRun {
            summary: bounded(queued),
            stop_delivery: Some(seq),
        },
        rolled_back_claim: claimed,
    })
    .map_err(|e| StoreError::Other(e.to_string()))?;
    bus.build_update_revision(&run_key(&queued.id), &bytes, claimed)
        .await?;
    Ok(())
}

// Bind queued progress and running stop support to the exact delivery.
// A registry entry may already name a different builder.
#[derive(serde::Serialize, serde::Deserialize)]
struct LiveRun {
    #[serde(flatten)]
    summary: Summary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop_delivery: Option<u64>,
}

fn progress_bytes(summary: Summary, seq: u64) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec(&LiveRun {
        stop_delivery: matches!(summary.status, BuildStatus::Queued | BuildStatus::Running)
            .then_some(seq),
        summary,
    })
    .map_err(|e| StoreError::Other(e.to_string()))
}

pub async fn claim_running(
    bus: &Bus,
    s: &Summary,
    revision: u64,
    seq: u64,
) -> Result<u64, StoreError> {
    // Only one claim can win against this revision. Fence copies retain
    // that identity, even if a later start has the same delivery and summary.
    #[derive(serde::Serialize)]
    struct Claim {
        #[serde(flatten)]
        live: LiveRun,
        claim_base: u64,
    }
    let bytes = serde_json::to_vec(&Claim {
        live: LiveRun {
            summary: bounded(s),
            stop_delivery: Some(seq),
        },
        claim_base: revision,
    })
    .map_err(|e| StoreError::Other(e.to_string()))?;
    Ok(bus
        .build_update_revision(&run_key(&s.id), &bytes, revision)
        .await?)
}

/// Internal queue management must never interrupt a job that won the claim.
pub async fn cancel_queued(bus: &Bus, id: &str) -> Result<Summary, StoreError> {
    cancel(bus, id, None, |_| true).await
}

const CANCELLING: &str = "cancellation requested: ";
const FINISHING: &str = "publishing build result";

pub fn finishing(s: &Summary) -> bool {
    s.status == BuildStatus::Running && s.reason.as_deref() == Some(FINISHING)
}

// If the local save failed, put a bounded candidate in the builder-only
// namespace before fencing the run. Like a saved local summary it is
// subject to any stop that won the fence. It is never a completion proof.
const CANDIDATE_PREFIX: &str = "completion.pending.";

fn candidate_key(seq: u64) -> String {
    format!("{CANDIDATE_PREFIX}{seq}")
}

/// A delivery-bound backup only. A later stop still applies to these steps.
pub async fn stage_candidate(
    bus: &Bus,
    job: &BuildJob,
    seq: u64,
    result: &Summary,
) -> Result<(), StoreError> {
    let candidate = BuildCompletion {
        v: BUILD_COMPLETION_VERSION,
        delivery: seq,
        job: job.clone(),
        summary: bounded(result),
    };
    candidate.check().map_err(StoreError::Other)?;
    let bytes = serde_json::to_vec(&candidate).map_err(|e| StoreError::Other(e.to_string()))?;
    bus.build_put(&candidate_key(seq), &bytes).await?;
    Ok(())
}

/// Retire the temporary copy before acknowledging the delivery, including
/// a replay that recovered a local summary or an already terminal run.
pub async fn retire_candidate(bus: &Bus, seq: u64) -> Result<(), StoreError> {
    let key = candidate_key(seq);
    if let Some(entry) = bus.build_get(&key).await? {
        bus.build_del_revision(&key, entry.revision).await?;
    }
    Ok(())
}

pub async fn saved_candidate(
    bus: &Bus,
    host: &str,
    job: &BuildJob,
    seq: u64,
) -> Result<Option<Summary>, StoreError> {
    let Some(entry) = bus.build_get(&candidate_key(seq)).await? else {
        return Ok(None);
    };
    let (s, _) = parse_completion_entry(&entry.value, entry.revision, host, job, seq)?;
    Ok(crate::request::owns_delivery(bus, job, host, seq)
        .await?
        .then_some(s))
}

/// Check under the idle guard, before an orphan stop. The running claim
/// names the delivery even if no local summary or publication marker survived.
pub async fn staged_for_run(
    bus: &Bus,
    run: &Summary,
    request: Option<&BuildJob>,
    movement: Option<&hgl_ai_proto::build::BuildMove>,
) -> Result<bool, StoreError> {
    let Some((live, revision)) = live_revision(bus, &run.id).await? else {
        return Ok(false);
    };
    if live.summary != *run {
        // The orphan CAS is already obsolete.
        return Ok(false);
    }
    let keys = match live.stop_delivery {
        Some(seq) => vec![candidate_key(seq)],
        // A legacy running row may lack the delivery number. Only a
        // backup newer than that claim can belong to it.
        None => bus.build_keys(CANDIDATE_PREFIX).await?,
    };
    for key in keys {
        let Some(entry) = bus.build_get(&key).await? else {
            continue;
        };
        if live.stop_delivery.is_none() && entry.revision <= revision {
            continue;
        }
        let Ok(candidate) = serde_json::from_slice::<BuildCompletion>(&entry.value) else {
            continue;
        };
        let job = &candidate.job;
        if candidate_key(candidate.delivery) == key
            && candidate.check().is_ok()
            && candidate.summary.host == run.host
            && job.id == run.id
            && job.repo == run.repo
            && Some(&job.head) == run.head.as_ref()
            && job.base == run.base
            && job.worktree == run.worktree
            && job.issue == run.issue.unwrap_or_default()
            && Some(&job.requester) == run.requester.as_ref()
            && request.is_none_or(|local| local == job)
            && movement.is_none_or(|m| m.owns_delivery(job, &run.host, candidate.delivery))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Serialize a stop with the start of final publication. No verdict, admission
/// result or completion may escape before this CAS. A pending stop wins even
/// when the watcher lost the race to the last step or the builder restarted.
pub async fn begin_publication(
    bus: &Bus,
    job: &BuildJob,
    seq: u64,
    result: &Summary,
    saved: bool,
) -> Result<Option<Summary>, StoreError> {
    let Some((mut run, revision)) = run_revision(bus, &job.id)
        .await?
        .filter(|(run, _)| !run.status.is_final())
    else {
        // The stop may have won after the local save, and rewriting that
        // file may have failed. The delivery's completion survives run
        // trimming. Keep the full local summary when the outcome agrees.
        return Ok(completion_result(bus, &result.host, job, seq)
            .await?
            .map(|(committed, _)| committed)
            .filter(|s| s.status != result.status || s.reason != result.reason));
    };
    if run.status != BuildStatus::Running
        || run.host != result.host
        || run.reason.as_deref() == Some(FINISHING)
    {
        return Ok(None);
    }
    let resolved = if let Some(reason) = stop_reason(&run) {
        // A previous publisher's durable completion always wins on replay.
        if let Some((committed, _)) = completion_result(bus, &result.host, job, seq).await? {
            return Ok(Some(committed));
        }
        Some(crate::summary::cancelled(result.clone(), reason))
    } else {
        None
    };
    if crate::request::owns_delivery(bus, job, &result.host, seq).await? {
        // A stop already owns the run revision. It needs the same durable
        // fallback as an ordinary publication if the local save failed.
        if !saved {
            stage_candidate(bus, job, seq, resolved.as_ref().unwrap_or(result)).await?;
        }
        if resolved.is_none() {
            run.reason = Some(FINISHING.into());
            run_update_revision(bus, &run, revision).await?;
        }
    }
    Ok(resolved)
}

pub use hgl_ai_proto::build::requested_stop;

pub fn stop_reason(s: &Summary) -> Option<&str> {
    let reason = s.reason.as_deref()?.strip_prefix(CANCELLING)?;
    (s.status == BuildStatus::Running && requested_stop(reason)).then_some(reason)
}

pub fn cancelling(s: &Summary) -> bool {
    stop_reason(s).is_some()
}

/// Cancel queued work immediately. For a claimed run, the execution owner
/// stops the process tree and publishes the final summary and receipt.
/// Recheck authority on every revision, including a concurrent claim.
pub async fn cancel(
    bus: &Bus,
    id: &str,
    running_reason: Option<&str>,
    allowed: impl Fn(&Summary) -> bool,
) -> Result<Summary, StoreError> {
    cancel_checked(bus, id, None, running_reason, |s, _| {
        std::future::ready(Ok(allowed(s)))
    })
    .await
}

/// Bind an automatic stop to the revision observed before checking the
/// forge and ownership. On conflict the caller needs a fresh observation.
pub async fn cancel_checked<F: Future<Output = Result<bool, StoreError>>>(
    bus: &Bus,
    id: &str,
    observed: Option<u64>,
    running_reason: Option<&str>,
    allowed: impl Fn(&Summary, Option<u64>) -> F,
) -> Result<Summary, StoreError> {
    const CONFLICTS: usize = 16;
    for attempt in 0..CONFLICTS {
        let Some((live, revision)) = live_revision(bus, id).await? else {
            return Err(StoreError::Other(format!("no build {id}")));
        };
        if let Some(expected) = observed
            && revision != expected
        {
            return Err(StoreError::Bus(hgl_ai_bus::BusError::Conflict {
                key: run_key(id),
                expected,
            }));
        }
        let s = live.summary;
        if !allowed(&s, live.stop_delivery).await? {
            return Err(StoreError::Other(format!(
                "not allowed to cancel build {id}"
            )));
        }
        if cancelling(&s) {
            return Ok(s);
        }
        if s.status == BuildStatus::Running {
            if !s.builder_job {
                return Err(StoreError::Other(format!("build {id} is a foreground run")));
            }
            if s.reason.as_deref() == Some(FINISHING) {
                return Err(StoreError::Other(format!("build {id} has already ended")));
            }
        }
        let result = if s.status == BuildStatus::Running
            && let Some(reason) = running_reason
        {
            if live.stop_delivery.is_none_or(|seq| seq == 0) {
                return Err(StoreError::Other(format!(
                    "the builder running {id} does not support running stops"
                )));
            }
            if !requested_stop(reason) {
                return Err(StoreError::Other("invalid build stop reason".into()));
            }
            let mut pending = s;
            pending.reason = Some(format!("{CANCELLING}{reason}"));
            run_update(bus, &pending, revision).await.map(|()| pending)
        } else {
            cancel_queued_revision(bus, s, revision).await
        };
        match result {
            Err(StoreError::Bus(hgl_ai_bus::BusError::Conflict { .. }))
                if observed.is_none() && attempt + 1 < CONFLICTS => {}
            other => return other,
        }
    }
    unreachable!("loop returns on the final attempt")
}

/// Cancel only the queued revision seen by the caller. A start followed by
/// a shutdown requeue must invalidate any ownership check on the old run.
pub async fn cancel_queued_revision(
    bus: &Bus,
    s: Summary,
    revision: u64,
) -> Result<Summary, StoreError> {
    cancel_queued_revision_for(bus, s, revision, CANCELLED).await
}

/// Retain the coordinator's reason in the same CAS that retires the delivery.
pub async fn cancel_queued_revision_for(
    bus: &Bus,
    s: Summary,
    revision: u64,
    reason: &'static str,
) -> Result<Summary, StoreError> {
    if !cancelled(reason) {
        return Err(StoreError::Other(
            "invalid queue cancellation reason".into(),
        ));
    }
    if s.status == BuildStatus::NotRun && s.reason.as_deref().is_some_and(cancelled) {
        return Ok(s);
    }
    if s.status != BuildStatus::Queued {
        return Err(StoreError::Other(format!("build {} is {}", s.id, s.status)));
    }
    let cancelled = crate::summary::not_run(s, reason);
    // A move can be committed but not yet republished. Keep its fence
    // through cancellation so recovery sends the winning delivery to
    // publish the cancellation receipt.
    let key = run_key(&cancelled.id);
    if let Some(raw) = bus.build_get(&key).await?
        && raw.revision == revision
        && let Ok(mut record) = serde_json::from_slice::<hgl_ai_proto::build::RunRecord>(&raw.value)
        && record.handoff.is_some()
    {
        record.summary = bounded(&cancelled);
        let bytes = serde_json::to_vec(&record).map_err(|e| StoreError::Other(e.to_string()))?;
        bus.build_update(&key, &bytes, revision).await?;
    } else {
        run_update(bus, &cancelled, revision).await?;
    }
    Ok(cancelled)
}

pub async fn run_revision(bus: &Bus, id: &str) -> Result<Option<(Summary, u64)>, StoreError> {
    Ok(live_revision(bus, id)
        .await?
        .map(|(s, revision)| (s.summary, revision)))
}

async fn live_revision(bus: &Bus, id: &str) -> Result<Option<(LiveRun, u64)>, StoreError> {
    let Some(e) = bus.build_get(&run_key(id)).await? else {
        return Ok(None);
    };
    let s: LiveRun = serde_json::from_slice(&e.value)
        .map_err(|e| StoreError::Other(format!("run.{id}: {e}")))?;
    if s.summary.id != id {
        return Err(StoreError::Other(
            "build summary id differs from its key".into(),
        ));
    }
    Ok(Some((s, e.revision)))
}

/// Bind local recovery to the delivery on the exact row being stopped.
pub async fn progress_delivery(
    bus: &Bus,
    id: &str,
    revision: u64,
) -> Result<Option<u64>, StoreError> {
    Ok(live_revision(bus, id)
        .await?
        .filter(|(_, seen)| *seen == revision)
        .and_then(|(live, _)| live.stop_delivery))
}

fn accepts_progress(current: &Summary, next: &Summary) -> bool {
    if cancelling(current) || current.status.is_final() || finishing(current) {
        return false;
    }
    if current.attempt.is_some()
        && current.attempt == next.attempt
        && next.status == BuildStatus::Running
    {
        return match current.status {
            // Only a fresh claim can take a requeued attempt back to Running.
            BuildStatus::Queued => false,
            BuildStatus::Running => current.ended_at.is_none() || next.ended_at.is_some(),
            _ => true,
        };
    }
    next.attempt >= current.attempt
}

/// A progress or requeue write must never erase the stop request before
/// the execution owner sees it or regress to an older drive. Recheck on
/// every CAS conflict, even within a single delivery.
async fn progress_revision(bus: &Bus, next: &Summary) -> Result<Option<u64>, StoreError> {
    match run_revision(bus, &next.id).await? {
        Some((s, _)) if !accepts_progress(&s, next) => Ok(None),
        Some((_, revision)) => Ok(Some(revision)),
        None => Ok(Some(0)),
    }
}

/// A foreground update sent before its supervisor died must not reopen an orphan stop.
pub async fn run_put_foreground_progress(bus: &Bus, s: &Summary) -> Result<(), StoreError> {
    if let Some(revision) = progress_revision(bus, s).await? {
        match run_update_revision(bus, s, revision).await {
            Ok(_) | Err(StoreError::Bus(BusError::Conflict { .. })) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Put `run.<id>` (the bounded copy); a final one also trims to [`RUN_RETENTION`].
pub async fn run_put(bus: &Bus, s: &Summary) -> Result<(), StoreError> {
    let b = bounded(s);
    let v = serde_json::to_vec(&b).map_err(|e| StoreError::Other(e.to_string()))?;
    bus.build_put(&run_key(&s.id), &v).await?;
    if s.status.is_final() {
        trim(bus, RUN_RETENTION).await?;
    }
    Ok(())
}

fn parse_completion_entry(
    bytes: &[u8],
    revision: u64,
    host: &str,
    job: &BuildJob,
    seq: u64,
) -> Result<(Summary, CompletionProvenance), StoreError> {
    let completion: BuildCompletion = serde_json::from_slice(bytes)
        .map_err(|e| StoreError::Other(format!("invalid completion.{seq}: {e}")))?;
    completion.check().map_err(StoreError::Other)?;
    if completion.delivery != seq || completion.job != *job || completion.summary.host != host {
        return Err(StoreError::Other(format!(
            "{} belongs to another build or delivery",
            completion_delivery_key(seq)
        )));
    }
    let proof = CompletionProvenance {
        delivery: seq,
        completion_rev: revision,
        digest: completion_digest(bytes),
    };
    Ok((completion.summary, proof))
}

/// Recover a valid builder completion for `(host, job, seq)` while this delivery still
/// owns the build, for redelivery after a failed local save and crash before `run.<id>`.
pub async fn completion_result(
    bus: &Bus,
    host: &str,
    job: &BuildJob,
    seq: u64,
) -> Result<Option<(Summary, CompletionProvenance)>, StoreError> {
    if seq == 0 {
        return Ok(None);
    }
    let key = completion_delivery_key(seq);
    let Some(entry) = bus.build_get(&key).await? else {
        return Ok(None);
    };
    let Ok((summary, proof)) = parse_completion_entry(&entry.value, entry.revision, host, job, seq)
    else {
        return Ok(None);
    };
    if !crate::request::owns_delivery(bus, job, host, seq).await? {
        return Ok(None);
    }
    Ok(Some((summary, proof)))
}

/// Write builder-authenticated completion evidence to `HGL_BUILD/completion.<seq>` before
/// publishing the winning terminal `run.<id>` CAS so non-verdict citations and recovery
/// lookups can verify the builder's bytes without trusting mutable run rows.
async fn completion_proof(
    bus: &Bus,
    summary: &Summary,
    job: &BuildJob,
    seq: u64,
) -> Result<Option<(Summary, CompletionProvenance)>, StoreError> {
    let completion = BuildCompletion {
        v: BUILD_COMPLETION_VERSION,
        delivery: seq,
        job: job.clone(),
        summary: summary.clone(),
    };
    completion.check().map_err(StoreError::Other)?;
    let bytes = serde_json::to_vec(&completion)
        .map_err(|_| StoreError::Other("encoding build completion".into()))?;
    let digest = completion_digest(&bytes);
    let key = completion_delivery_key(seq);
    if !crate::request::owns_delivery(bus, job, &summary.host, seq).await? {
        return Ok(None);
    }
    match bus.build_update_revision(&key, &bytes, 0).await {
        Ok(completion_rev) => Ok(Some((
            summary.clone(),
            CompletionProvenance {
                delivery: seq,
                completion_rev,
                digest,
            },
        ))),
        Err(BusError::Conflict { .. }) => {
            let Some(existing) = bus.build_get(&key).await? else {
                return Err(StoreError::Other(format!(
                    "{key} conflict without active entry"
                )));
            };
            let (existing_summary, proof) = parse_completion_entry(
                &existing.value,
                existing.revision,
                &summary.host,
                job,
                seq,
            )?;
            if !crate::request::owns_delivery(bus, job, &summary.host, seq).await? {
                return Ok(None);
            }
            Ok(Some((existing_summary, proof)))
        }
        Err(e) => Err(e.into()),
    }
}

/// Bind a terminal result when publication keeps the existing run. If this
/// result wins, retain its full local details for the publisher.
pub async fn bind_completion(
    bus: &Bus,
    result: &Summary,
    job: &BuildJob,
    seq: u64,
) -> Result<Option<Summary>, StoreError> {
    let portable = bounded(result);
    let Some((committed, _)) = completion_proof(bus, &portable, job, seq).await? else {
        return Ok(None);
    };
    Ok(Some(if committed == portable {
        result.clone()
    } else {
        committed
    }))
}

/// Write only while this delivery still owns the build. A resumed writer with an
/// outstanding CAS cannot overwrite the summary of the replacement builder.
pub async fn run_put_claimed(
    bus: &Bus,
    s: &Summary,
    job: &BuildJob,
    seq: u64,
) -> Result<bool, StoreError> {
    let key = run_key(&s.id);
    let summary = bounded(s);
    let mut failures = Vec::new();
    let value = if summary.status.is_final() {
        let Some((summary, proof)) = completion_proof(bus, &summary, job, seq).await? else {
            return Ok(false);
        };
        failures = Box::pin(rerun::eligible(bus, job, &summary, seq)).await?;
        let retries = failures.iter().map(|f| f.id().to_owned()).collect();
        let record = RunRecord {
            summary,
            completion: Some(proof),
            handoff: None,
        };
        #[derive(serde::Serialize)]
        struct Terminal {
            #[serde(flatten)]
            record: RunRecord,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            retries: Vec<String>,
        }
        serde_json::to_vec(&Terminal { record, retries })
            .map_err(|_| StoreError::Other("encoding build run record".into()))?
    } else {
        progress_bytes(summary, seq)?
    };
    let mut attempts_left = 16;
    loop {
        attempts_left -= 1;
        let revision = if s.status.is_final() {
            bus.build_revision(&key).await?
        } else if let Some(revision) = progress_revision(bus, s).await? {
            revision
        } else {
            return Ok(false);
        };
        // Read the run revision first, then reserve each index slot on
        // every attempt. Eviction fences that revision before dropping a
        // pending ID, so a displaced write must reserve its slots again.
        for failure in &failures {
            Box::pin(failure.index(bus, job)).await?;
        }
        if !crate::request::owns_delivery(bus, job, &s.host, seq).await? {
            return Ok(false);
        }
        match bus.build_update_revision(&key, &value, revision).await {
            Ok(_) => {
                if s.status.is_final() {
                    trim(bus, RUN_RETENTION).await?;
                }
                return Ok(true);
            }
            Err(BusError::Conflict { .. }) if attempts_left > 0 => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Show a builder job that waits in its builder's queue (hgl-ai#1530): `s` is its queued
/// summary with its place and why it waits. Written only where the run has no record or
/// a queued one of the same builder, at the revision read, and while this delivery owns
/// the build; never over a started, ended or cancelled run. `false`: not written.
pub async fn run_put_queued(
    bus: &Bus,
    s: &Summary,
    job: &BuildJob,
    seq: u64,
) -> Result<bool, StoreError> {
    let revision = bus.build_revision(&run_key(&s.id)).await?;
    let value = match run_revision(bus, &s.id).await? {
        None => s.clone(),
        Some((prev, seen)) => {
            if seen != revision || prev.status != BuildStatus::Queued || prev.host != s.host {
                return Ok(false);
            }
            let mut next = prev;
            next.queue_position = s.queue_position;
            // A job a shutdown requeued keeps saying so (fleet health counts it).
            if next.reason.as_deref() != Some(SHUTDOWN_REQUEUE) {
                next.reason = s.reason.clone();
            }
            next
        }
    };
    if !crate::request::owns_delivery(bus, job, &s.host, seq).await? {
        return Ok(false);
    }
    let bytes = progress_bytes(bounded(&value), seq)?;
    bus.build_update_revision(&run_key(&value.id), &bytes, revision)
        .await?;
    Ok(true)
}

/// A displaced builder may have had a verdict CAS outstanding at handoff.
/// Its old verdict still identifies the pending build, but cannot judge it.
pub async fn effective_verdict(bus: &Bus, text: &str) -> Result<Option<VerdictValue>, StoreError> {
    let Some(mut v) = VerdictValue::parse(text) else {
        return Ok(None);
    };
    if let Some(id) =
        v.id.as_deref()
            .filter(|id| hgl_ai_proto::build::check_build_id(id).is_ok())
        && let Some(m) = crate::request::movement(bus, id).await?
        && !m.owns_verdict(&v)
    {
        v.demote();
    }
    Ok(Some(v))
}

/// The current value in a verdict key for exactly `head` on `main`, considering the
/// current bucket and its legacy mirror. A judged value outranks a pending or refused one.
pub async fn recorded_verdict(
    bus: &Bus,
    key: &str,
    head: &str,
    main: &str,
) -> Result<Option<VerdictValue>, StoreError> {
    Ok(read_recorded(bus, key, head, main)
        .await?
        .1
        .filter(|v| v.is_for(head, main)))
}

/// Preserve the gate's mirror precedence even when the legacy copy is newer.
pub async fn read_recorded(
    bus: &Bus,
    key: &str,
    head: &str,
    main: &str,
) -> Result<(String, Option<VerdictValue>), StoreError> {
    let current = bus.verdict_get(key).await?;
    let raw = current
        .as_ref()
        .map(|e| e.value.trim().to_string())
        .unwrap_or_default();
    let v = Box::pin(effective_verdict(bus, &raw)).await?;
    if v.as_ref()
        .is_some_and(|v| v.is_for(head, main) && v.judged())
    {
        return Ok((raw, v));
    }
    if let Some(legacy) = bus.state_get(key).await? {
        let text = legacy.value.trim().to_string();
        let parsed = Box::pin(effective_verdict(bus, &text)).await?;
        // A displaced verdict retains only the pending build ID. It cannot
        // shadow the active builder's running bound or not-run reason in the other bucket.
        let rank = |v: Option<&VerdictValue>| {
            v.filter(|v| v.is_for(head, main))
                .map(|v| v.builder.is_some())
        };
        let legacy_rank = rank(parsed.as_ref());
        let current_rank = rank(v.as_ref());
        if parsed
            .as_ref()
            .is_some_and(|v| v.is_for(head, main) && v.judged())
            || legacy_rank > current_rank
            || (legacy_rank.is_some()
                && legacy_rank == current_rank
                && current
                    .as_ref()
                    .is_none_or(|e| legacy.created_nanos > e.created_nanos))
        {
            return Ok((text, parsed));
        }
    }
    Ok((raw, v))
}

/// The verdicts of a gate's pull request and verdict name, for BUILD-15's same-tree
/// veto (hgl-ai#600) as a builder applies it before a gate takes another execution's
/// pass (hgl-ai#2354).
pub struct SameTree<'a> {
    pub repo: &'a str,
    pub pr: u64,
    pub name: &'a str,
    pub recipe: u64,
    pub tree: &'a str,
}

impl SameTree<'_> {
    /// The failures that can veto, before rerun replacements, as BUILD-15 reads them
    /// (`crates/gh` `tree_verdicts`): each a `fail` of `tree` under `recipe` in its own
    /// ordinary pair key. A cold or full key's failure judges another kind of build.
    pub fn failures<'v>(
        &self,
        found: &'v [(String, VerdictValue)],
    ) -> Vec<&'v (String, VerdictValue)> {
        found
            .iter()
            .filter(|(key, v)| {
                v.word == VerdictWord::Fail
                    && v.recipe == Some(self.recipe)
                    && v.tree.as_deref() == Some(self.tree)
                    && *key
                        == hgl_ai_proto::build::verdict_key(
                            self.repo,
                            self.pr,
                            self.name,
                            &v.head,
                            &v.main,
                            self.recipe,
                        )
            })
            .collect()
    }

    /// Whether a failure of the tree vetoes reuse, read now: every ordinary key of the
    /// pull request and verdict name, each as its current writer's
    /// ([`effective_verdict`]). A failure a verified rerun replaced vetoes nothing, as
    /// for BUILD-15 (`crates/gh` `rerun::replacement`).
    pub async fn failed(&self, bus: &Bus) -> Result<bool, StoreError> {
        let prefix = format!(
            "{}{}.",
            hgl_ai_proto::build::verdict_prefix(self.repo, self.pr),
            self.name
        );
        let mut found = Vec::new();
        for key in bus.verdict_keys(&prefix).await? {
            if key[prefix.len()..].contains('.') {
                continue;
            }
            let Some(e) = bus.verdict_get(&key).await? else {
                continue;
            };
            if let Some(v) = Box::pin(effective_verdict(bus, e.value.trim())).await? {
                found.push((key, v));
            }
        }
        for (key, fail) in self.failures(&found) {
            if !Box::pin(self.replaced(bus, key, fail)).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn replaced(
        &self,
        bus: &Bus,
        key: &str,
        fail: &VerdictValue,
    ) -> Result<bool, StoreError> {
        let (Some(id), Some(_)) = (&fail.id, fail.delivery) else {
            return Ok(false);
        };
        if hgl_ai_proto::build::check_build_id(id).is_err() {
            return Ok(false);
        }
        let Some(hint) = bus.verdict_get(&rerun::key(self.repo, self.pr, id)).await? else {
            return Ok(false);
        };
        let Some(failure) = rerun::verified_failure(bus, key, fail).await? else {
            return Ok(false);
        };
        Ok(failure.winner(bus, &hint.value).await?.is_some())
    }
}

/// Whether a gate job already has a pass or fail for its exact pair and recipe.
pub async fn verdict_exists(bus: &Bus, job: &BuildJob, recipe: u64) -> Result<bool, StoreError> {
    let (Some(key), Some(base)) = (job.verdict_key(recipe), &job.base) else {
        return Ok(false);
    };
    let judged = async |value: &str| -> Result<bool, StoreError> {
        Ok(effective_verdict(bus, value)
            .await?
            .is_some_and(|v| v.judged() && v.is_for(&job.head, base)))
    };
    if let Some(e) = bus.verdict_get(&key).await?
        && judged(&e.value).await?
    {
        return Ok(true);
    }
    match bus.state_get(&key).await? {
        Some(e) => judged(&e.value).await,
        None => Ok(false),
    }
}

/// Write a gate build's verdict (BUILD-15) from its summary, or `running` (bounded by
/// `until`) while it builds, in the key of what it judges: its head, the `main` commit it
/// was asked to merge onto, and the recipe revision it runs ([`BuildJob::verdict_key`]). In that key
/// `pass` and `fail` are final: a later build of the same pair replaces only `running` or
/// `not-run` (compare-and-set on the revision); `Ok(false)` when the key was final. Nothing
/// for a job that is no gate build, or a build that never read its recipe (the gate reads
/// why from the run).
pub async fn verdict_put(
    bus: &Bus,
    job: &BuildJob,
    s: &Summary,
    running_until: Option<String>,
) -> Result<bool, StoreError> {
    verdict_put_for(bus, job, s, running_until, None).await
}

/// Publish a verdict for the builder's JetStream delivery.
pub async fn verdict_put_claimed(
    bus: &Bus,
    job: &BuildJob,
    s: &Summary,
    running_until: Option<String>,
    seq: u64,
) -> Result<bool, StoreError> {
    verdict_put_for(bus, job, s, running_until, Some(seq)).await
}

/// Whether the recipe `recipe` of `repo` declares a release gate whose steps `s` held.
pub async fn release_held(
    bus: &Bus,
    repo: &str,
    recipe: u64,
    s: &Summary,
) -> Result<bool, StoreError> {
    Ok(recipe_get(bus, repo, Some(recipe))
        .await?
        .is_some_and(|stored| {
            stored
                .recipe
                .release
                .as_ref()
                .is_some_and(|r| r.held(&stored.recipe, s.platform, &s.steps))
        }))
}

async fn verdict_put_for(
    bus: &Bus,
    job: &BuildJob,
    s: &Summary,
    running_until: Option<String>,
    delivery: Option<u64>,
) -> Result<bool, StoreError> {
    let (Some(base), Some(recipe)) = (&job.base, s.recipe_rev) else {
        return Ok(true);
    };
    let Some(key) = job.verdict_key(recipe) else {
        return Ok(true);
    };
    if s.base_sha.as_ref().is_some_and(|m| m != base) {
        return Err(StoreError::Other(format!(
            "{}: merged onto {} for a verdict on {base}; not written",
            s.id,
            s.base_sha.as_deref().unwrap_or_default()
        )));
    }
    let mut v = match running_until {
        Some(until) => VerdictValue {
            head: job.head.clone(),
            main: base.clone(),
            word: VerdictWord::Running,
            id: Some(s.id.clone()),
            builder: Some(s.host.clone()),
            recipe: Some(recipe),
            delivery,
            until: Some(until),
            tree: None,
            full: false,
            release: false,
            base_tree: None,
            reason: None,
        },
        None => match VerdictValue::of(s) {
            Some(v) => v,
            None => return Ok(true),
        },
    };
    // A build that stopped before its merge still judged nothing about this pair: say so
    // in its key.
    v.main = base.clone();
    v.delivery = delivery;
    // Full only where the job asked for it and no step was chosen or left out by path.
    v.full = job.full && v.judged() && s.ran_full();
    // The recipe this build ran says which steps make a release cut's pass; its own
    // summary, held in hand, says they passed (hgl-ai#2441). A failed read is no answer: it
    // stops the write, for a final verdict cannot be replaced once published without the
    // scope. A recipe the hub no longer holds declares nothing.
    if v.judged() {
        v.release = release_held(bus, &job.repo, recipe, s).await?;
    }
    let text = v.render();
    // Legacy writers arbitrate through HGL_STATE. If the new bucket already has a
    // final value, use that value instead of introducing a contradictory legacy one.
    let mut proposed = false;
    for _ in 0..16 {
        let new = bus.verdict_get(&key).await?;
        let old = bus.state_get(&key).await?;
        if let Some(m) = crate::request::movement(bus, &job.id).await?
            && !delivery.is_some_and(|seq| m.owns_delivery(job, &s.host, seq))
        {
            return Ok(false);
        }
        let final_value =
            async |entry: Option<&hgl_ai_bus::StateEntry>| -> Result<bool, StoreError> {
                let Some(e) = entry else { return Ok(false) };
                Ok(effective_verdict(bus, &e.value)
                    .await?
                    .is_some_and(|v| v.judged() && v.is_for(&job.head, base)))
            };
        let legacy_final = final_value(old.as_ref()).await?;
        let new_final = final_value(new.as_ref()).await?;
        if legacy_final && new_final {
            // Existing conflicting final values cannot safely be rewritten.
            return Ok(old.as_ref().is_some_and(|e| e.value == text)
                && new.as_ref().is_some_and(|e| e.value == text));
        }
        let desired = if legacy_final {
            &old.as_ref().expect("legacy final").value
        } else if new_final {
            &new.as_ref().expect("new final").value
        } else if proposed {
            match &old {
                Some(e) => &e.value,
                None => return Ok(false),
            }
        } else {
            &text
        };
        if old.as_ref().is_none_or(|e| e.value != *desired) {
            match bus
                .state_update(&key, desired, old.as_ref().map_or(0, |e| e.revision))
                .await
            {
                Ok(_) => {
                    proposed = true;
                    continue;
                }
                Err(BusError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        if new.as_ref().is_some_and(|e| e.value == *desired) {
            return Ok(*desired == text);
        }
        // Do not mirror a stale non-final value over a newer value. A concurrent
        // mirror after this check changes the new bucket revision and fails our CAS.
        let latest = bus.state_get(&key).await?;
        if latest.as_ref().map(|e| e.revision) != old.as_ref().map(|e| e.revision) {
            continue;
        }
        match bus
            .verdict_update(&key, desired, new.as_ref().map_or(0, |e| e.revision))
            .await
        {
            Ok(_) => return Ok(*desired == text),
            Err(BusError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(StoreError::Other(format!(
        "{key} kept changing; not mirrored"
    )))
}

/// Whether pull request `repo#pr` is merged or closed, as GitHub says (BUILD-15): `Err`
/// when that could not be told (GitHub unreachable, a `hold`, no such pull request).
/// Cleanup on closure requires this fact, even when prompted by a note.
pub type PrEnded = std::sync::Arc<
    dyn Fn(
            String,
            u64,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, String>> + Send>>
        + Send
        + Sync,
>;

/// The pull request a verdict key belongs to: `verdict.<repo>.<pr>.<name>.<pair>` read from
/// the right, since a repository's name may hold dots.
pub fn verdict_pr(key: &str) -> Option<(String, u64)> {
    let (slot, _pair) = key.strip_prefix("verdict.")?.rsplit_once('.')?;
    slot_pr(slot)
}

/// Both key formats use `<repo>.<pr>.<name>`; only the repo may contain dots.
fn slot_pr(slot: &str) -> Option<(String, u64)> {
    let (owner, _name) = slot.rsplit_once('.')?;
    let (repo, pr) = owner.rsplit_once('.')?;
    Some((repo.to_string(), pr.parse().ok()?))
}

type TrainRequests = BTreeMap<(String, u64), Vec<(String, u64)>>;

/// Snapshot the current slot revisions before asking GitHub. A reopened PR can replace a
/// request while the builder is checking its state.
async fn train_requests(bus: &Bus, prefix: &str) -> Result<TrainRequests, StoreError> {
    let mut requests = TrainRequests::new();
    for key in bus.state_keys(prefix).await? {
        if let Some(pr) = key.strip_prefix(TRAIN_BUILD_PREFIX).and_then(slot_pr)
            && let Some(entry) = bus.state_get(&key).await?
        {
            requests.entry(pr).or_default().push((key, entry.revision));
        }
    }
    Ok(requests)
}

/// Delete every verdict and train request of `repo#pr` if GitHub says it ended. Returns
/// how many went; `Ok(None)` when it is open or that could not be told (nothing went).
pub async fn verdicts_purge(
    bus: &Bus,
    ended: &PrEnded,
    repo: &str,
    pr: u64,
) -> Result<Option<usize>, StoreError> {
    let slots = train_requests(bus, &train_build_prefix(repo, pr))
        .await?
        .remove(&(repo.to_owned(), pr))
        .unwrap_or_default();
    purge_if_ended(bus, ended, repo, pr, slots).await
}

async fn purge_if_ended(
    bus: &Bus,
    ended: &PrEnded,
    repo: &str,
    pr: u64,
    slots: Vec<(String, u64)>,
) -> Result<Option<usize>, StoreError> {
    match ended(repo.to_string(), pr).await {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(_) => {
            tracing::info!("{repo} #{pr}: GitHub state unavailable; keeping build keys");
            return Ok(None);
        }
    }
    let prefix = verdict_prefix(repo, pr);
    // A dotted repository can start with this PR's entire prefix. Each verdict has
    // at most two remaining components (name and pair, or just the legacy name).
    let belongs = |k: &String| k[prefix.len()..].split('.').count() <= 2;
    let mut keys = bus.state_keys(&prefix).await?;
    keys.retain(belongs);
    let mut new_keys = bus.verdict_keys(&prefix).await?;
    new_keys.retain(belongs);
    for k in &keys {
        bus.state_del(k).await?;
    }
    for k in &new_keys {
        bus.verdict_del(k).await?;
    }
    let mut removed = keys.len() + new_keys.len();
    for (key, revision) in slots {
        match bus.state_update(&key, "", revision).await {
            Ok(_) => removed += 1,
            Err(BusError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(removed))
}

/// Sweep the verdict keys: those the hub wrote more than `max_age` seconds before `now`
/// (Unix seconds, the hub's clock; never a requester's build id), and, with `ended`, those
/// of pull requests GitHub reports merged or closed, including train requests for PRs
/// with no verdict yet. Only verdicts age out. Returns how many keys went.
pub async fn verdicts_sweep(
    bus: &Bus,
    now: i64,
    max_age: i64,
    ended: Option<&PrEnded>,
) -> Result<usize, StoreError> {
    let mut n = 0;
    for key in bus.state_keys("gate.build.").await? {
        if let Some(e) = bus.state_get(&key).await?
            && now - e.created > max_age
        {
            match bus.state_update(&key, "", e.revision).await {
                Ok(_) => n += 1,
                Err(BusError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    let mut prs = if ended.is_some() {
        train_requests(bus, TRAIN_BUILD_PREFIX).await?
    } else {
        BTreeMap::new()
    };
    for k in bus.state_keys("verdict.").await? {
        let Some(e) = bus.state_get(&k).await? else {
            continue;
        };
        if now - e.created > max_age {
            bus.state_del(&k).await?;
            n += 1;
        } else if let Some(p) = verdict_pr(&k) {
            prs.entry(p).or_default();
        }
    }
    for k in bus.verdict_keys("verdict.").await? {
        let Some(e) = bus.verdict_get(&k).await? else {
            continue;
        };
        if now - e.created > max_age {
            bus.verdict_del(&k).await?;
            n += 1;
        } else if let Some(p) = verdict_pr(&k) {
            prs.entry(p).or_default();
        }
    }
    if let Some(ended) = ended {
        for ((repo, pr), slots) in prs {
            n += purge_if_ended(bus, ended, &repo, pr, slots)
                .await?
                .unwrap_or(0);
        }
    }
    Ok(n)
}

/// Whether this hub user may write both the current and legacy gate verdicts.
pub async fn may_write_verdicts(bus: &Bus, host: &str) -> Result<bool, StoreError> {
    Ok(verdict_write_denial(bus, host).await?.is_none())
}

/// Why this hub user may not write the gate verdicts ([`Bus::verdict_write_denial`]).
pub async fn verdict_write_denial(bus: &Bus, host: &str) -> Result<Option<String>, StoreError> {
    Ok(bus.verdict_write_denial(host).await?)
}

/// Delete the oldest runs beyond `keep`. Returns how many went.
pub async fn trim(bus: &Bus, keep: usize) -> Result<usize, StoreError> {
    let keys = bus.build_keys("run.").await?;
    let n = keys.len().saturating_sub(keep);
    let now = chrono::Utc::now().timestamp();
    let cutoff = now - hgl_ai_bus::NOTES_MAX_AGE.as_secs() as i64;
    let mut removed = 0;
    for key in &keys[..n] {
        let Some(e) = bus.build_get(key).await? else {
            continue;
        };
        if let Ok(s) = serde_json::from_slice::<Summary>(&e.value) {
            if active(s.status)
                || e.created > cutoff
                    && (s.status == BuildStatus::Queued || recorded_refusal(&s).is_some())
            {
                // Keep active runs for their owner and refusals while a delivery can still arrive.
                continue;
            }
            if rerun::retained(bus, &s, &e.value).await? {
                continue;
            }
            if run_key(&s.id) == *key
                && let Err(error) = crate::flakes::archive(bus, &s, now).await
            {
                // Keep the original for the next trim. Metrics must not delay a verdict.
                tracing::warn!(%error, "deferring build trim for step rates");
                continue;
            }
        }
        match bus.build_del_revision(key, e.revision).await {
            Ok(()) => removed += 1,
            Err(BusError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(removed)
}

pub async fn run_get(bus: &Bus, id: &str) -> Result<Option<Summary>, StoreError> {
    Ok(run_revision(bus, id).await?.map(|(run, _)| run))
}

/// Measurements for actual executions in the retained run records (BUILD-7).
#[derive(Default, Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AdmissionStats {
    /// The key scan cannot prove coverage of every completion in the window.
    pub incomplete: bool,
    pub host_oom: usize,
    pub median_admission_wait_ms: Option<u64>,
}

#[derive(Default)]
pub struct AdmissionSamples {
    host_oom: usize,
    waits: Vec<u64>,
}

impl AdmissionSamples {
    pub fn record(
        &mut self,
        s: &Summary,
        include: impl FnOnce(chrono::DateTime<chrono::Utc>) -> bool,
    ) {
        if !s.builder_job
            || s.reused.is_some()
            || !s.status.is_final()
            || !s
                .ended_at
                .as_deref()
                .and_then(hgl_ai_proto::parse_stamp)
                .is_some_and(include)
        {
            return;
        }
        if s.status == BuildStatus::NotRun
            && s.reason.as_deref() == Some(hgl_ai_proto::build::HOST_OOM)
        {
            self.host_oom += 1;
        }
        self.waits
            .extend(s.steps.iter().filter_map(|step| step.admission_wait_ms));
    }

    pub fn finish(self) -> AdmissionStats {
        let Self {
            host_oom,
            mut waits,
        } = self;
        waits.sort_unstable();
        let n = waits.len();
        AdmissionStats {
            // Both key filters are bounded by a proxy for completion time.
            // Even an empty sample cannot establish a zero count.
            incomplete: true,
            host_oom,
            median_admission_wait_ms: (n > 0).then(|| waits[(n - 1) / 2].midpoint(waits[n / 2])),
        }
    }
}

pub async fn admission_stats(
    bus: &Bus,
    include: impl Fn(chrono::DateTime<chrono::Utc>) -> bool,
) -> Result<AdmissionStats, BusError> {
    use futures::{StreamExt, TryStreamExt};
    let keys = bus.build_run_keys_in(&include).await?;
    let mut reads = futures::stream::iter(keys.into_iter().map(|key| async move {
        let entry = bus.build_get(&key).await?;
        Ok::<_, BusError>((key, entry))
    }))
    .buffer_unordered(16);
    let mut samples = AdmissionSamples::default();
    while let Some((key, entry)) = reads.try_next().await? {
        if let Some(entry) = entry
            && let Ok(s) = serde_json::from_slice::<Summary>(&entry.value)
            && run_key(&s.id) == key
        {
            samples.record(&s, &include);
        }
    }
    Ok(samples.finish())
}

/// Recent runs, newest first: at most `limit`, of `repo` if given, failed ones only if
/// `failed` (fail and not-run).
pub async fn runs(
    bus: &Bus,
    repo: Option<&str>,
    failed: bool,
    limit: usize,
) -> Result<Vec<Summary>, StoreError> {
    let mut keys = bus.build_keys("run.").await?;
    keys.reverse();
    let mut out = Vec::new();
    for k in keys {
        if out.len() >= limit {
            break;
        }
        let Some(e) = bus.build_get(&k).await? else {
            continue;
        };
        let Ok(s) = serde_json::from_slice::<Summary>(&e.value) else {
            continue;
        };
        if repo.is_some_and(|r| r != s.repo) {
            continue;
        }
        if failed && !matches!(s.status.as_str(), "fail" | "not-run") {
            continue;
        }
        out.push(s);
    }
    Ok(out)
}

/// The body of a build receipt: the summary as JSON, bounded when large.
pub fn receipt_body(s: &Summary) -> String {
    let full = serde_json::to_string(&crate::summary::portable(s)).unwrap_or_default();
    if full.len() <= RECEIPT_LIMIT {
        full
    } else {
        serde_json::to_string(&bounded(s)).unwrap_or_default()
    }
}

/// Send a local run's receipt of `s` from `from` to `to`, without attempting a builder-only
/// hub event. A summary without a full head cannot be a receipt (PROTO-10) and is not sent.
pub async fn send_receipt(
    bus: &Bus,
    from: &Seat,
    to: &Seat,
    s: &Summary,
    issue: u64,
) -> Result<(), StoreError> {
    publish_receipt_inner(bus, from, to, s, issue, None, ReceiptRoute::Ordinary).await
}

pub use hgl_ai_proto::build::{
    CompletionDedupKey, ReceiptCheck, ReceiptGeneration, ReceiptTrust, ResolvedReceipt,
};

/// Older untagged receipts still work for a build that has never moved. After
/// handoff the broker's message ID and the retained job must both match.
pub fn current_receipt(
    movement: &crate::request::BuildMove,
    reply: &hgl_ai_bus::StreamNote,
    msg_id: Option<&str>,
    summary: &Summary,
) -> bool {
    hgl_ai_bus::current_legacy_receipt(movement, reply, msg_id, summary)
}

/// Validate and resolve a build receipt or coordinator build-recovery notice across
/// protected (`hgl.notes.builder.*`, `hgl.notes.build-recovery.*`) and legacy
/// (`hgl.notes.*`) subjects without upgrading legacy receipts to protected trust.
pub async fn resolve_receipt(
    bus: &Bus,
    reply: &hgl_ai_bus::StreamNote,
    msg_id: Option<&str>,
    expected_id: Option<&str>,
) -> Result<ReceiptCheck, StoreError> {
    Ok(bus
        .resolve_build_receipt(reply, msg_id, expected_id)
        .await?)
}

/// One event per build, with no recipient in its identity: reply and notify deduplicate.
/// None for a worktree build that ran (hgl-ai#1321): it gives no verdict, so no verdict
/// event may say it did; the receipt note still reaches its requester. One that did not
/// run is a fact about the builder, as for any build, and publishes as `not-run`.
fn build_event(
    note: &Note,
    summary: &Summary,
    generation: Option<ReceiptGeneration>,
) -> Option<hgl_ai_proto::Event> {
    if summary.worktree && summary.status != BuildStatus::NotRun {
        return None;
    }
    use sha2::{Digest, Sha256};

    let mut event = hgl_ai_proto::Event::for_note(note).expect("a build receipt has an event");
    event.id = generation.map_or_else(
        || {
            format!(
                "build-{}",
                &hex::encode(Sha256::digest(summary.id.as_bytes()))[..24]
            )
        },
        ReceiptGeneration::event_id,
    );
    event.kind = if summary.status == BuildStatus::NotRun {
        hgl_ai_proto::EventKind::NotRun
    } else {
        hgl_ai_proto::EventKind::Verdict
    };
    event.progress = Some(summary.id.clone());
    Some(event)
}

/// A durable receipt identity shared by the executing builder and expiry recovery.
pub async fn publish_receipt(
    bus: &Bus,
    from: &Seat,
    to: &Seat,
    s: &Summary,
    issue: u64,
    generation: Option<ReceiptGeneration>,
) -> Result<(), StoreError> {
    publish_receipt_inner(bus, from, to, s, issue, generation, ReceiptRoute::WithEvent).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiptRoute {
    Ordinary,
    WithEvent,
    Protected,
}

/// A full suite needs evidence on the protected builder subject. It never
/// publishes a PR verdict or accepts an ordinary reply as delivery proof.
pub async fn publish_job_receipt(
    bus: &Bus,
    from: &Seat,
    to: &Seat,
    s: &Summary,
    job: &BuildJob,
    seq: u64,
) -> Result<(), StoreError> {
    let route = if job.is_full_suite() {
        ReceiptRoute::Protected
    } else {
        ReceiptRoute::WithEvent
    };
    publish_receipt_inner(
        bus,
        from,
        to,
        s,
        job.issue,
        Some(ReceiptGeneration::Delivery(seq)),
        route,
    )
    .await
}

/// Complete an interrupted delivery on the ordinary receipt path. A retained
/// receipt is never authority to emit a builder verdict event.
pub async fn relay_receipt(
    bus: &Bus,
    from: &Seat,
    to: &Seat,
    s: &Summary,
    issue: u64,
    seq: u64,
) -> Result<(), StoreError> {
    publish_receipt_inner(
        bus,
        from,
        to,
        s,
        issue,
        Some(ReceiptGeneration::Delivery(seq)),
        ReceiptRoute::Ordinary,
    )
    .await
}

async fn publish_receipt_inner(
    bus: &Bus,
    from: &Seat,
    to: &Seat,
    s: &Summary,
    issue: u64,
    generation: Option<ReceiptGeneration>,
    route: ReceiptRoute,
) -> Result<(), StoreError> {
    let Some(head) = s
        .head
        .clone()
        .filter(|h| hgl_ai_proto::check_head(h).is_ok())
    else {
        return Err(StoreError::Other(format!(
            "build {} has no commit to name; no receipt sent",
            s.id
        )));
    };
    let mut n = Note::new(from.clone(), to.clone(), Kind::Receipt, receipt_body(s));
    n.repo = Some(s.repo.clone());
    n.head = Some(head);
    n.base = s.base.clone();
    n.issue = issue;
    let msg_id = generation.map_or_else(|| n.msg_id(), |generation| generation.message_id(to));
    if let Some(generation) = generation {
        if route == ReceiptRoute::Protected {
            hgl_ai_bus::check_note(&n).map_err(|e| StoreError::Other(e.to_string()))?;
            let subject = to.builder_subject();
            let retained = || bus.retained_note_on(&subject, generation.sequence(), &msg_id);
            let copy = match retained().await? {
                Some(copy) => copy,
                None => {
                    if !bus.send_builder_receipt(&n, &msg_id).await?.duplicate {
                        return Ok(());
                    }
                    // Message IDs deduplicate across subjects. Retry until
                    // the protected copy exists or the collision expires.
                    retained().await?.ok_or_else(|| {
                        BusError::Nats(format!(
                            "duplicate {msg_id} without a protected builder receipt"
                        ))
                    })?
                }
            };
            n.created_at.clone_from(&copy.note.created_at);
            return if copy.note == n {
                Ok(())
            } else {
                Err(StoreError::Other(format!(
                    "conflicting protected receipt {msg_id}"
                )))
            };
        }
        if bus
            .retained_note(Some(to), generation.sequence(), &msg_id)
            .await?
            .is_none()
            && let Err(e) = bus.send_with_id(&n, &msg_id).await
        {
            // The bus reports an oversized envelope as a NATS error too.
            // A reconnect cannot repair an invalid receipt.
            hgl_ai_bus::check_note(&n).map_err(|invalid| StoreError::Other(invalid.to_string()))?;
            return Err(e.into());
        }
    } else {
        bus.send(&n).await?;
    }
    if route == ReceiptRoute::WithEvent
        && let Some(event) = build_event(&n, s, generation)
    {
        bus.publish_hub_event_best_effort(&event).await;
    }
    Ok(())
}

/// The summary of build `id` from its receipt: a `receipt` from a builder
/// (`builder-*`) whose summary is that build's. Anything else on the reply address is not
/// the build's result.
pub fn parse_receipt(n: &Note, id: &str) -> Result<Summary, StoreError> {
    if n.kind != Kind::Receipt || !n.sender.as_str().starts_with("builder-") {
        return Err(StoreError::Other(format!(
            "a {} from {} is not a builder's receipt",
            n.kind, n.sender
        )));
    }
    let s: Summary = serde_json::from_str(n.body.trim())
        .map_err(|_| StoreError::Other("invalid build receipt summary".into()))?;
    if s.id != id {
        return Err(StoreError::Other("receipt build id mismatch".into()));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hgl-ai#2354 r5: BUILD-15's same-tree veto as the builder applies it. A pass of
    /// the tree on one base and a failure of it on another vetoes reuse. Only a failure
    /// in its own ordinary pair key counts, as BUILD-15 reads them: a cold or full
    /// key's failure, another tree's or another recipe's vetoes nothing.
    #[test]
    fn only_an_ordinary_failure_of_the_same_tree_vetoes_reuse() {
        use hgl_ai_proto::build::{cold_verdict_key, full_verdict_key, verdict_key};
        let (head, tree) = ("1".repeat(40), "3".repeat(40));
        let same = SameTree {
            repo: "demo",
            pr: 70,
            name: "linux",
            recipe: 5,
            tree: &tree,
        };
        let value = |word: &str, main: &str, recipe: u64, tree: &str| {
            VerdictValue::parse(&format!(
                "{head} {main} {word} b-1 lab1 r{recipe}@7 tree={tree}"
            ))
            .unwrap()
        };
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let key = |main: &str, recipe| verdict_key("demo", 70, "linux", &head, main, recipe);
        let pass = (key(&a, 5), value("pass", &a, 5, &tree));
        let fail = (key(&b, 5), value("fail", &b, 5, &tree));
        assert_eq!(same.failures(&[pass.clone(), fail.clone()]), [&fail]);
        assert!(same.failures(std::slice::from_ref(&pass)).is_empty());
        let others = [
            pass,
            (
                cold_verdict_key("demo", 70, "linux", &head, &b, 5),
                fail.1.clone(),
            ),
            (
                full_verdict_key("demo", 70, "linux", &head, &b, 5),
                fail.1.clone(),
            ),
            (key(&b, 5), value("fail", &b, 5, &"4".repeat(40))),
            (key(&b, 4), value("fail", &b, 4, &tree)),
            // A value in a key that is not its own pair's.
            (key(&a, 5), fail.1.clone()),
        ];
        assert!(same.failures(&others).is_empty());
    }

    #[test]
    fn a_review_blob_parses_as_stored_and_never_keeps_a_foreign_record() {
        let seat = Seat::new("w11").unwrap();
        let recipe = "repo = 'x'\n[[step]]\nname = 't'\nrun = 'true'\n";
        for input in [
            recipe.to_string(),
            format!("\u{feff}{recipe}"),
            format!("# imported-by: other\n{recipe}"),
            format!("\u{feff}# imported-by: other\n{recipe}"),
        ] {
            let blob = review_blob(&input, &seat, None);
            assert_eq!(blob, format!("# imported-by: w11\n{recipe}"));
            assert!(Recipe::parse(&blob).is_ok());
            assert_eq!(imported_by(&blob), Some("w11"));
            assert_eq!(review_head(&blob), None);
        }
    }

    #[test]
    fn a_review_blob_records_its_full_head_and_pr_and_drops_an_earlier_source() {
        let seat = Seat::new("controller").unwrap();
        let recipe = "repo = 'x'\n[[step]]\nname = 't'\nrun = 'true'\n";
        let head = "a".repeat(40);
        let source = ReviewSource {
            head: &head,
            pr: Some(1522),
            source_repo: None,
        };
        let earlier = format!(
            "# imported-by: w1\n# head: {}\n# pr: 7\n{recipe}",
            "b".repeat(40)
        );
        for input in [recipe.to_string(), earlier] {
            let blob = review_blob(&input, &seat, Some(source));
            assert_eq!(
                blob,
                format!("# imported-by: controller\n# head: {head}\n# pr: 1522\n{recipe}")
            );
            assert!(Recipe::parse(&blob).is_ok());
            assert_eq!(review_head(&blob), Some(head.as_str()));
            assert_eq!(review_pr(&blob), Some(1522));
        }
        // An earlier source without a pull request is dropped as well.
        let earlier = format!("# imported-by: w1\n# head: {}\n{recipe}", "b".repeat(40));
        assert_eq!(
            review_blob(&earlier, &seat, None),
            format!("# imported-by: controller\n{recipe}")
        );
        let unnamed = review_blob(
            recipe,
            &seat,
            Some(ReviewSource {
                head: &head,
                pr: None,
                source_repo: None,
            }),
        );
        assert_eq!(review_head(&unnamed), Some(head.as_str()));
        assert_eq!(review_pr(&unnamed), None);
        // A short or misplaced head, or a pull request without a head, is no record.
        let short = format!("# imported-by: w1\n# head: {}\n", &head[..12]);
        assert_eq!(review_head(&short), None);
        assert_eq!(review_head(&format!("# head: {head}\n")), None);
        assert_eq!(review_pr("# imported-by: w1\n# pr: 3\n"), None);
        let zero = format!("# imported-by: w1\n# head: {head}\n# pr: 0\n");
        assert_eq!(review_pr(&zero), None);
    }

    #[test]
    fn a_cross_repository_revision_keeps_only_its_verified_source() {
        let seat = Seat::new("controller").unwrap();
        let head = "a".repeat(40);
        let recipe = "repo = 'target'\n[[step]]\nname = 't'\nrun = 'true'\n";
        let exported = format!(
            "# imported-by: prior source-repo: prior-repo\n# head: {head}\n# pr: 9\n{recipe}"
        );
        let source = ReviewSource {
            head: &head,
            pr: Some(41),
            source_repo: Some("verified"),
        };
        let blob = review_blob(&exported, &seat, Some(source));
        let stored = Stored {
            key: "review-recipe.target".into(),
            recipe: Recipe::parse(&blob).unwrap(),
            text: blob,
            revision: 1,
            created: 0,
        };
        assert_eq!(stored.recipe.repo, "target");
        assert_eq!(stored.imported_by(), Some("controller"));
        assert_eq!(stored.head(), Some(head.as_str()));
        assert_eq!(stored.pr(), Some(41));
        assert_eq!(stored.source_repo(), Some("verified"));
        assert_eq!(
            review_blob(&stored.text, &seat, None),
            format!("# imported-by: controller\n{recipe}")
        );

        let active = Stored {
            key: "recipe.target".into(),
            ..stored
        };
        assert_eq!(active.source_repo(), None);
    }

    #[test]
    fn only_a_review_revision_claims_an_importer() {
        let recipe = format!(
            "# imported-by: prior\n# head: {}\n# pr: 9\nrepo = 'x'\n[[step]]\nname = 't'\nrun = 'true'\n",
            "c".repeat(40)
        );
        let recipe = recipe.as_str();
        let stored = |key: &str| Stored {
            key: key.into(),
            text: recipe.into(),
            recipe: Recipe::parse(recipe).unwrap(),
            revision: 1,
            created: 0,
        };
        assert_eq!(stored("review-recipe.x").imported_by(), Some("prior"));
        assert_eq!(
            stored("review-recipe.x").head(),
            Some("c".repeat(40).as_str())
        );
        assert_eq!(stored("review-recipe.x").pr(), Some(9));
        assert_eq!(stored("review-recipe.x").source_repo(), None);
        assert_eq!(stored("recipe.x").imported_by(), None);
        assert_eq!(stored("recipe.x").head(), None);
        assert_eq!(stored("recipe.x").pr(), None);
    }

    #[test]
    fn imported_by_reads_only_a_valid_first_line_record() {
        assert_eq!(imported_by("# imported-by: w11\nrepo = 'x'\n"), Some("w11"));
        assert_eq!(imported_by("repo = 'x'\n# imported-by: w11\n"), None);
        assert_eq!(imported_by("# imported-by: Bad Seat\n"), None);
        assert_eq!(imported_by("# imported-by: \n"), None);
        assert_eq!(imported_by(""), None);
    }

    #[test]
    fn late_progress_cannot_reopen_an_interrupted_or_replaced_attempt() {
        let legacy = serde_json::json!({
            "v": 1, "id": "build-1", "repo": "demo", "host": "builder",
            "platform": "linux", "executor": "local", "status": "running",
            "started_at": "20261205T041000Z", "log_dir": "", "steps": []
        });
        let mut first: Summary = serde_json::from_value(legacy).unwrap();
        assert!(first.attempt.is_none() && first.previous_attempts.is_empty());
        let old = first.clone();
        first.attempt = Some(1);
        let mut stopped = first.clone();
        stopped.ended_at = Some("20261205T041100Z".into());
        let mut second = first.clone();
        second.attempt = Some(2);
        assert!(accepts_progress(&old, &first));
        assert!(accepts_progress(&first, &stopped));
        assert!(!accepts_progress(&stopped, &first));
        assert!(accepts_progress(&stopped, &second));
        let mut queued = first.clone();
        queued.status = BuildStatus::Queued;
        assert!(accepts_progress(&first, &queued));
        assert!(!accepts_progress(&queued, &first));
        assert!(!accepts_progress(&queued, &stopped));
        assert!(accepts_progress(&queued, &second));
        for stale in [old, first, stopped] {
            assert!(!accepts_progress(&second, &stale));
        }
        let mut done = second.clone();
        done.status = BuildStatus::Pass;
        assert!(!accepts_progress(&done, &second));
    }

    #[test]
    fn build_receipts_map_to_verdict_and_not_run_events() {
        let mut note = Note::new(
            Seat::new("builder-test").unwrap(),
            Seat::new("controller").unwrap(),
            Kind::Receipt,
            "result",
        );
        note.created_at = "20261205T041100Z".into();
        note.repo = Some("hgl-ai".into());
        note.issue = 365;
        note.head = Some("f53393f1a64070639cdb34a8ad9ef0a752ce3101".into());
        let mut summary: Summary = serde_json::from_value(serde_json::json!({
            "v": 1, "id": "build-1", "repo": "hgl-ai", "host": "builder-test",
            "platform": "linux", "executor": "local", "status": "pass",
            "started_at": "20261205T041000Z", "log_dir": "", "steps": []
        }))
        .unwrap();
        for (status, kind) in [
            (BuildStatus::Pass, hgl_ai_proto::EventKind::Verdict),
            (BuildStatus::Fail, hgl_ai_proto::EventKind::Verdict),
            (BuildStatus::NotRun, hgl_ai_proto::EventKind::NotRun),
        ] {
            summary.status = status;
            let event =
                build_event(&note, &summary, Some(ReceiptGeneration::Delivery(12))).unwrap();
            assert_eq!(event.kind, kind);
            assert_eq!(event.id, "build-receipt-12");
            assert_eq!(event.commit, note.head);
            assert_eq!(event.pr, Some(365));
            assert_eq!(event.task.as_ref().unwrap().issue, 365);
            assert_eq!(event.progress.as_deref(), Some("build-1"));
            event.check().unwrap();
        }
        let mut notify = note.clone();
        notify.recipient = Seat::new("w5").unwrap();
        assert_eq!(
            build_event(&note, &summary, Some(ReceiptGeneration::Delivery(12)))
                .unwrap()
                .id,
            build_event(&notify, &summary, Some(ReceiptGeneration::Delivery(12)))
                .unwrap()
                .id
        );
        assert_eq!(
            build_event(&note, &summary, None).unwrap().id,
            build_event(&notify, &summary, None).unwrap().id
        );
    }

    /// hgl-ai#1321: a worktree build that ran gives no verdict, so it publishes no
    /// verdict event, whatever its status; one that did not run is still a `not-run`.
    #[test]
    fn a_worktree_build_publishes_no_verdict_event() {
        let mut note = Note::new(
            Seat::new("builder-test").unwrap(),
            Seat::new("controller").unwrap(),
            Kind::Receipt,
            "result",
        );
        note.repo = Some("hgl-ai".into());
        note.issue = 365;
        note.head = Some("f53393f1a64070639cdb34a8ad9ef0a752ce3101".into());
        let mut summary: Summary = serde_json::from_value(serde_json::json!({
            "v": 3, "id": "build-1", "repo": "hgl-ai", "host": "builder-test",
            "platform": "linux", "executor": "local", "status": "pass",
            "started_at": "20261205T041000Z", "log_dir": "", "steps": [],
            "worktree": true
        }))
        .unwrap();
        for status in [BuildStatus::Pass, BuildStatus::Fail, BuildStatus::Stopped] {
            summary.status = status;
            for generation in [None, Some(ReceiptGeneration::Delivery(12))] {
                assert!(
                    build_event(&note, &summary, generation).is_none(),
                    "{status}"
                );
            }
        }
        summary.status = BuildStatus::NotRun;
        let event = build_event(&note, &summary, None).unwrap();
        assert_eq!(event.kind, hgl_ai_proto::EventKind::NotRun);
        summary.worktree = false;
        summary.status = BuildStatus::Pass;
        let event = build_event(&note, &summary, None).unwrap();
        assert_eq!(event.kind, hgl_ai_proto::EventKind::Verdict);
    }
}
