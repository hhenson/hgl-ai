//! Builder admission (docs/build.md BUILD-26, hgl-ai#1662): identical non-gate jobs share
//! one execution. Before a claimed job checks out, its builder reads the admission record
//! of the job's identity (`HGL_BUILD/completion.admit.<digest>`, builder-written only):
//! it runs as the leader, follows the leader still running, or answers from the leader's
//! recent pass. Every change of a record is a compare-and-set on the revision read, so
//! two builders racing on one identity run it once. Seats write nothing here: whatever
//! client sent the job, the builder that claims it decides.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::build::{
    ADMISSION_VERSION, Admission, BuildJob, BuildStatus, ReuseKind, Reused, Summary, admission_key,
};

use crate::store::StoreError;

/// How often a follower reads the record of the build it follows.
pub const FOLLOW_POLL: Duration = Duration::from_secs(5);
/// A leader whose builder is missing from this many reads in a row is gone.
pub const ABSENT_READS: u32 = 3;
/// Compare-and-set conflicts one admission tolerates before it runs unrecorded.
const CONFLICTS: u32 = 16;
/// How long the builder sweep keeps an admission record, from the hub's last write.
pub const ADMISSION_KEEP: Duration = Duration::from_secs(2 * 86_400);
/// The file in a job's log directory naming the record it leads.
pub const ADMISSION_FILE: &str = "admission";

/// A builder's admission settings (`[builder] dedupe`, `reuse_pass_hours`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub dedupe: bool,
    /// How long after its end a pass answers an identical job; `None`: never.
    pub reuse_pass: Option<Duration>,
}

impl Policy {
    pub fn from_config(b: &hgl_ai_config::builder::Builder) -> Policy {
        Policy {
            dedupe: b.dedupe,
            reuse_pass: (b.reuse_pass_hours > 0)
                .then(|| Duration::from_secs(u64::from(b.reuse_pass_hours) * 3600)),
        }
    }
}

impl Default for Policy {
    fn default() -> Policy {
        Policy::from_config(&hgl_ai_config::builder::Builder::default())
    }
}

/// What a lane's result depends on besides the job: its platform and toolchain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaneFacts {
    pub platform: String,
    pub arch: String,
    pub executor: String,
    pub image_digest: Option<String>,
    pub toolchains: BTreeMap<String, String>,
}

/// Everything a builder job's result depends on, in canonical text. Requester, seat,
/// issue number, build id and note time are left out: they do not change the result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity(String);

impl Identity {
    /// `None`: the job is not admitted (a gate build, which BUILD-15 dedupes by its
    /// verdict key; a train base; a `base` that names a branch and so can move).
    pub fn of(job: &BuildJob, recipe_rev: u64, plan: &[&str], lane: &LaneFacts) -> Option<Self> {
        if job.verdict.is_some() || job.full || !job.train_base.is_empty() {
            return None;
        }
        hgl_ai_proto::check_head(&job.head).ok()?;
        if let Some(base) = &job.base
            && hgl_ai_proto::check_head(base).is_err()
        {
            return None;
        }
        // The trigger the builder gives the job (PR or main) changes which steps run.
        let pr = job.issue > 0 || job.base.is_some();
        let tools: Vec<String> = lane
            .toolchains
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let text = serde_json::json!({
            "v": 1,
            "repo": job.repo,
            "head": job.head,
            "base": job.base,
            "pr": pr,
            "recipe": recipe_rev,
            "steps": plan,
            "keep_going": job.keep_going,
            "cold": job.cold,
            "worktree": job.worktree,
            "platform": lane.platform,
            "arch": lane.arch,
            "executor": lane.executor,
            "image": lane.image_digest,
            "tools": tools,
        })
        .to_string();
        Some(Identity(text))
    }

    pub fn key(&self) -> String {
        admission_key(&self.0)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The job being admitted.
#[derive(Debug, Clone)]
pub struct Me {
    pub id: String,
    pub label: String,
    /// How long its execution may take: its steps' time limits and a margin.
    pub budget: Duration,
}

/// What the claiming builder does with the job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Run it: it leads the record (`Some(key)`), or no record could be kept (`None`).
    Run(Option<String>),
    /// Answer with the leader's final summary.
    Answer(Box<Summary>, ReuseKind),
}

/// The hub as admission sees it. The builder's is [`BusHub`]; tests script one.
#[allow(async_fn_in_trait)]
pub trait Hub {
    async fn read(&mut self, key: &str) -> Result<Option<(Admission, u64)>, StoreError>;
    /// Write at `revision` (zero: create). `false`: another writer came first.
    async fn write(&mut self, key: &str, a: &Admission, revision: u64) -> Result<bool, StoreError>;
    /// The builder `label` is on the hub and serving.
    async fn live(&mut self, label: &str) -> Result<bool, StoreError>;
    /// The job now follows `leader`: show it.
    async fn following(&mut self, leader: &Admission);
    fn now(&self) -> DateTime<Utc>;
}

/// One reading of the record.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Lead,
    Answer(ReuseKind),
    Follow,
}

fn decide(
    a: &Admission,
    me: &Me,
    policy: &Policy,
    now: DateTime<Utc>,
    followed: Option<&str>,
    gone: bool,
) -> Step {
    if a.leader == me.id {
        return Step::Lead;
    }
    if let Some(s) = &a.ended {
        let judged = matches!(s.status, BuildStatus::Pass | BuildStatus::Fail);
        // The run it attached to decides it, pass or fail.
        if judged && followed == Some(a.leader.as_str()) {
            return Step::Answer(ReuseKind::Attached);
        }
        let ended = s.ended_at.as_deref().and_then(hgl_ai_proto::parse_stamp);
        let recent = match (policy.reuse_pass, ended) {
            (Some(w), Some(at)) => chrono::Duration::from_std(w).is_ok_and(|w| now < at + w),
            _ => false,
        };
        return if s.status == BuildStatus::Pass && recent {
            Step::Answer(ReuseKind::Pass)
        } else {
            Step::Lead
        };
    }
    let expired = hgl_ai_proto::parse_stamp(&a.until).is_none_or(|until| now >= until);
    if expired || gone {
        Step::Lead
    } else {
        Step::Follow
    }
}

fn lead(identity: &Identity, me: &Me, now: DateTime<Utc>) -> Admission {
    let until = now + chrono::Duration::from_std(me.budget).unwrap_or(chrono::Duration::days(1));
    Admission {
        v: ADMISSION_VERSION,
        identity: identity.as_str().to_string(),
        leader: me.id.clone(),
        label: me.label.clone(),
        admitted_at: hgl_ai_proto::utc_stamp(now),
        until: hgl_ai_proto::utc_stamp(until),
        ended: None,
    }
}

/// Admit `me` under `identity`. `Ok(None)`: `cancelled` turned true while it followed.
pub async fn admit<H: Hub>(
    hub: &mut H,
    me: &Me,
    identity: &Identity,
    policy: &Policy,
    cancelled: impl Fn() -> bool,
) -> Result<Option<Outcome>, StoreError> {
    let key = identity.key();
    let mut conflicts = 0;
    // The leader followed, and how many reads in a row its builder was missing.
    let mut followed: Option<String> = None;
    let mut absent = 0;
    loop {
        let read = hub.read(&key).await?;
        let now = hub.now();
        let (step, revision) = match &read {
            None => (Step::Lead, 0),
            Some((a, _)) if a.identity != identity.as_str() || a.v != ADMISSION_VERSION => {
                tracing::warn!("admission record {key} holds another identity; not recorded");
                return Ok(Some(Outcome::Run(None)));
            }
            Some((a, revision)) => {
                if followed.as_deref() != Some(a.leader.as_str()) {
                    absent = 0;
                }
                let gone = absent >= ABSENT_READS;
                (
                    decide(a, me, policy, now, followed.as_deref(), gone),
                    *revision,
                )
            }
        };
        match step {
            Step::Lead => {
                if hub.write(&key, &lead(identity, me, now), revision).await? {
                    return Ok(Some(Outcome::Run(Some(key))));
                }
                conflicts += 1;
                if conflicts >= CONFLICTS {
                    tracing::warn!("admission record {key} kept changing; not recorded");
                    return Ok(Some(Outcome::Run(None)));
                }
            }
            Step::Answer(how) => {
                let (a, _) = read.expect("an answer comes from a record");
                let s = a.ended.expect("an answer is an ended leader's");
                return Ok(Some(Outcome::Answer(s, how)));
            }
            Step::Follow => {
                let (a, _) = read.as_ref().expect("a leader to follow");
                if followed.as_deref() != Some(a.leader.as_str()) {
                    followed = Some(a.leader.clone());
                    hub.following(a).await;
                }
                absent = if hub.live(&a.label).await.unwrap_or(true) {
                    0
                } else {
                    absent + 1
                };
                if cancelled() {
                    return Ok(None);
                }
                tokio::time::sleep(FOLLOW_POLL).await;
                if cancelled() {
                    return Ok(None);
                }
            }
        }
    }
}

/// Record the leader's final summary in the record it leads (`key`). Nothing when
/// another job has taken the record over. `Err`: try again.
pub async fn conclude<H: Hub>(hub: &mut H, key: &str, s: &Summary) -> Result<(), StoreError> {
    for _ in 0..CONFLICTS {
        let Some((mut a, revision)) = hub.read(key).await? else {
            return Ok(());
        };
        if a.leader != s.id || a.ended.is_some() {
            return Ok(());
        }
        a.ended = Some(Box::new(crate::summary::bounded(s)));
        if hub.write(key, &a, revision).await? {
            return Ok(());
        }
    }
    Err(StoreError::Other(format!(
        "admission record {key} kept changing"
    )))
}

/// `own` (the claimed job's running summary) answered with `leader`'s result.
pub fn answer(mut own: Summary, leader: &Summary, how: ReuseKind, now: DateTime<Utc>) -> Summary {
    own.status = leader.status;
    own.reason = leader.reason.clone();
    own.not_run_cause = leader.not_run_cause;
    own.recipe_rev = leader.recipe_rev;
    own.checkout_sha = leader.checkout_sha.clone();
    own.tree = leader.tree.clone();
    own.base_sha = leader.base_sha.clone();
    own.slot = leader.slot;
    own.log_dir = leader.log_dir.clone();
    own.steps = leader.steps.clone();
    own.total_steps = leader.total_steps;
    own.errors = leader.errors.clone();
    own.errors_total = leader.errors_total;
    own.tests = leader.tests.clone();
    own.warnings_total = leader.warnings_total;
    own.warnings = leader.warnings.clone();
    own.reused = Some(Reused {
        from: leader.id.clone(),
        host: leader.host.clone(),
        how,
    });
    own.wall_ms = hgl_ai_proto::parse_stamp(&own.started_at)
        .and_then(|at| u64::try_from((now - at).num_milliseconds()).ok())
        .unwrap_or(0);
    own.ended_at = Some(hgl_ai_proto::utc_stamp(now));
    own
}

/// The builder's hub. `following` shows the follower's run as running, attached.
pub struct BusHub<'a, F> {
    pub bus: &'a Bus,
    pub show: F,
}

impl<F, Fut> Hub for BusHub<'_, F>
where
    F: FnMut(Admission) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    async fn read(&mut self, key: &str) -> Result<Option<(Admission, u64)>, StoreError> {
        let Some(e) = self.bus.build_get(key).await? else {
            return Ok(None);
        };
        match serde_json::from_slice(&e.value) {
            Ok(a) => Ok(Some((a, e.revision))),
            // Never read as a leader: creating over it conflicts, and the job runs
            // unrecorded once that has happened often enough.
            Err(err) => {
                tracing::warn!("admission record {key}: {err}");
                Ok(None)
            }
        }
    }

    async fn write(&mut self, key: &str, a: &Admission, revision: u64) -> Result<bool, StoreError> {
        let v = serde_json::to_vec(a).map_err(|e| StoreError::Other(e.to_string()))?;
        match self.bus.build_update(key, &v, revision).await {
            Ok(_) => Ok(true),
            Err(BusError::Conflict { .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    async fn live(&mut self, label: &str) -> Result<bool, StoreError> {
        Ok(self
            .bus
            .builders()
            .await?
            .iter()
            .any(|b| b.label == label && b.power.awake() && b.state != "retired"))
    }

    async fn following(&mut self, leader: &Admission) {
        (self.show)(leader.clone()).await;
    }

    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Remove admission records the hub wrote more than `age` ago (the builder sweep): an
/// older one answers nothing a pass window or a running build still needs.
pub async fn sweep(bus: &Bus, now_secs: i64, age: Duration) -> Result<usize, StoreError> {
    let cutoff = now_secs - i64::try_from(age.as_secs()).unwrap_or(i64::MAX);
    let mut removed = 0;
    for key in bus
        .build_keys(hgl_ai_proto::build::ADMISSION_PREFIX)
        .await?
    {
        let Some(e) = bus.build_get(&key).await? else {
            continue;
        };
        if e.created >= cutoff {
            continue;
        }
        match bus.build_del_revision(&key, e.revision).await {
            Ok(()) => removed += 1,
            Err(BusError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
