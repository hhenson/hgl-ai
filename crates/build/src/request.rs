//! Sending a `build` job to a builder (BUILD-6): choosing a builder of the platform, the
//! queued summary on the hub, and the note. `build run --platform` and the merge gate's
//! gate builds (BUILD-15) send through here.

use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{
    BUILD_VERSION, BuildJob, BuildStatus, BuilderRecord, ChangeSlot, Platform, Summary, Tests,
    VerdictValue, run_key,
};
use hgl_ai_proto::{Kind, Note, Seat, utc_now_stamp};

use crate::store::{self, StoreError};

/// Durable handoff of one build. A delivery at or below `through` belongs to
/// an expired lane. Its replacement carries the same job and a newer sequence.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BuildMove {
    pub through: u64,
    pub job: BuildJob,
    pub to: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
}

impl BuildMove {
    pub fn owns_delivery(&self, job: &BuildJob, label: &str, seq: u64) -> bool {
        self.job == *job && self.owns_generation(label, seq)
    }

    pub(crate) fn owns_generation(&self, label: &str, seq: u64) -> bool {
        self.through < seq && self.to.as_deref() == Some(label)
    }

    pub fn owns_verdict(&self, v: &VerdictValue) -> bool {
        v.id.as_ref() == Some(&self.job.id)
            && self.job.head == v.head
            && self.job.base.as_ref() == Some(&v.main)
            && v.builder
                .as_deref()
                .zip(v.delivery)
                .is_some_and(|(label, seq)| self.owns_generation(label, seq))
    }
}

pub fn move_key(id: &str) -> String {
    format!("moved.build.{id}")
}

/// The run CAS fences the old writer and records the destination before it can
/// be dispatched. The journal keeps that fence when later summaries are trimmed.
pub async fn movement(bus: &Bus, id: &str) -> Result<Option<BuildMove>, StoreError> {
    hgl_ai_proto::build::check_build_id(id)
        .map_err(|_| StoreError::Other("invalid build id".into()))?;
    #[derive(serde::Deserialize)]
    struct Pending {
        handoff: Option<BuildMove>,
    }
    let pending = bus
        .build_get(&run_key(id))
        .await?
        .map(|e| serde_json::from_slice::<Pending>(&e.value))
        .transpose()
        .map_err(|_| StoreError::Other("invalid build summary".into()))?
        .and_then(|p| p.handoff);
    let saved = bus
        .state_get(&move_key(id))
        .await?
        .map(|e| serde_json::from_str::<BuildMove>(&e.value))
        .transpose()
        .map_err(|_| StoreError::Other("invalid build handoff".into()))?;
    let latest = saved.into_iter().chain(pending).max_by_key(|m| m.through);
    if latest.as_ref().is_some_and(|m| m.job.id != id) {
        return Err(StoreError::Other("build handoff id mismatch".into()));
    }
    Ok(latest)
}

/// A handoff retires every delivery through its source sequence. Only the
/// frozen envelope on the selected builder may produce further effects.
pub async fn owns_delivery(
    bus: &Bus,
    job: &BuildJob,
    label: &str,
    seq: u64,
) -> Result<bool, StoreError> {
    Ok(movement(bus, &job.id)
        .await?
        .is_none_or(|m| m.owns_delivery(job, label, seq)))
}

/// The builder of `platform` to send to: `label` if given, else a ready one, the one that
/// holds the build slot of `change` first (hgl-ai#1065), then the least busy, else a
/// reachable one, else any active one (the job waits for it). A job no ready builder holds
/// the slot of builds cold, and its summary says so.
pub fn choose(
    builders: &[BuilderRecord],
    platform: Platform,
    label: Option<&str>,
    change: Option<&ChangeSlot>,
) -> Option<BuilderRecord> {
    let mut c: Vec<&BuilderRecord> = builders
        .iter()
        .filter(|b| b.power.awake() && b.platform == platform && b.state != "retired")
        .filter(|b| label.is_none_or(|l| b.label == l))
        .collect();
    if label.is_some() {
        return c.first().map(|b| (*b).clone());
    }
    c.retain(|b| b.state == "active");
    c.sort_by_key(|b| {
        (
            !b.ready(),
            !change.is_some_and(|slot| b.change_slots.contains(slot)),
            !b.reachable,
            b.busy * 1000 / b.slots.max(1),
            b.label.clone(),
        )
    });
    c.first().map(|b| (*b).clone())
}

/// The summary of a job sent and not started, as `build status` shows it until the builder
/// takes it.
pub fn queued(job: &BuildJob, b: &BuilderRecord) -> Summary {
    Summary {
        builder_job: true,
        slot: None,
        worktree: job.worktree,
        queued_ms: None,
        checkout_sha: None,
        tree: None,
        v: BUILD_VERSION,
        id: job.id.clone(),
        repo: job.repo.clone(),
        head: Some(job.head.clone()),
        base: job.base.clone(),
        base_sha: None,
        dirty: job.worktree,
        host: b.label.clone(),
        platform: b.platform,
        executor: b.executor.clone(),
        proxy: b.proxy.clone(),
        requester: Some(job.requester.clone()),
        issue: (job.issue > 0).then_some(job.issue),
        status: BuildStatus::Queued,
        reason: None,
        not_run_cause: None,
        recipe_rev: None,
        started_at: utc_now_stamp(),
        ended_at: None,
        wall_ms: 0,
        log_dir: String::new(),
        steps: Vec::new(),
        total_steps: None,
        errors: Vec::new(),
        errors_total: 0,
        tests: Tests::default(),
        warnings_total: 0,
        warnings: Default::default(),
    }
}

/// Send `job` from `sender` to builder `b`. The builder creates the run record when it
/// claims the job, so an ordinary seat needs only its note grant and read access to builds.
pub async fn send(
    bus: &Bus,
    sender: Seat,
    b: &BuilderRecord,
    job: &BuildJob,
) -> Result<(), StoreError> {
    bus.send(&note(sender, b, job)?).await?;
    Ok(())
}

/// Record a queued summary before sending, for the coordinator/lander paths that support
/// cancelling or recovering a job before a builder claims it.
pub async fn send_recorded(
    bus: &Bus,
    sender: Seat,
    b: &BuilderRecord,
    job: &BuildJob,
) -> Result<(), StoreError> {
    store::run_put(bus, &queued(job, b)).await?;
    send(bus, sender, b, job).await
}

/// The build envelope, also kept by the train until it has been published.
pub fn note(sender: Seat, b: &BuilderRecord, job: &BuildJob) -> Result<Note, StoreError> {
    let body = serde_json::to_string(job).map_err(|e| StoreError::Other(e.to_string()))?;
    let mut n = Note::new(sender, b.inbox.clone(), Kind::Build, body);
    n.repo = Some(job.repo.clone());
    n.head = Some(job.head.clone());
    n.base = job.base.clone();
    n.issue = job.issue;
    Ok(n)
}
