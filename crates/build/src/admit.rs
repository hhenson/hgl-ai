//! Builder admission (docs/build.md BUILD-26, hgl-ai#1662): identical non-gate jobs share
//! one execution. At inbox acceptance and again at claim, the lane reads the record
//! of the job's identity (`HGL_BUILD/completion.admit.<digest>`, builder-written only):
//! it runs as the leader, follows the leader still running, or answers from the leader's
//! recent pass. Every change of a record is a compare-and-set on the revision read, so
//! two builders racing on one identity run it once. Seats write nothing here: whatever
//! client sent the job, the builder that claims it decides.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::build::{
    ADMISSION_VERSION, Admission, BuildJob, BuildStatus, ReuseKind, Reused, Summary, admission_key,
};
use serde::{Deserialize, Serialize};

use crate::store::StoreError;

/// How often a follower reads the record of the build it follows.
pub const FOLLOW_POLL: Duration = Duration::from_secs(5);
/// A leader whose builder is missing from this many reads in a row is gone.
pub const ABSENT_READS: u32 = 3;
/// Compare-and-set conflicts one admission tolerates before it runs unrecorded.
const CONFLICTS: u32 = 16;
/// How long the builder sweep keeps an ended admission record or a leader's result,
/// from the hub's last write: a day beyond the longest pass window
/// ([`hgl_ai_config::builder::MAX_REUSE_PASS_HOURS`]). A record whose leader may still
/// run (before its `until`) is kept however old.
pub const ADMISSION_KEEP: Duration =
    Duration::from_secs((hgl_ai_config::builder::MAX_REUSE_PASS_HOURS as u64 + 24) * 3600);
/// The file in a job's log directory naming the record its last execution led, and that
/// execution's recipe revision ([`save_lead`]).
pub const ADMISSION_FILE: &str = "admission";
/// The file in a job's log directory naming the leader it attached to ([`save_attached`]).
pub const ATTACHED_FILE: &str = "admission-attached";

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
            reuse_pass: (b.reuse_pass_hours > 0).then(|| {
                let hours = b
                    .reuse_pass_hours
                    .min(hgl_ai_config::builder::MAX_REUSE_PASS_HOURS);
                Duration::from_secs(u64::from(hours) * 3600)
            }),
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
    /// The lane's label: part of every identity, so no job shares another lane's build.
    pub label: String,
    /// `[builder.sdk]`: SDK names and prefixes. A prefix is no verified identity of
    /// the SDK in it.
    pub sdks: BTreeMap<String, String>,
    pub sdk_commits: BTreeMap<String, String>,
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
    /// verdict key, a fresh nightly or release suite, a train base, or a movable branch).
    pub fn of(job: &BuildJob, recipe_rev: u64, plan: &[&str], lane: &LaneFacts) -> Option<Self> {
        // A measurement must own its execution even when an identical
        // ordinary build is running and could be stopped on the next push.
        if job.measurement
            || job.is_release()
            || job.verdict.is_some()
            || job.full
            || !job.train_base.is_empty()
        {
            return None;
        }
        hgl_ai_proto::check_head(&job.head).ok()?;
        if let Some(base) = &job.base
            && hgl_ai_proto::check_head(base).is_err()
        {
            return None;
        }
        // Selection and admission must agree even when the task number is
        // only attribution for a pinned worktree review.
        let trigger = crate::selection::job_trigger(job, job.base.clone());
        // A new period or release must exercise the suite even on an unchanged tree.
        if job.is_full_suite() {
            return None;
        }
        // One lane only (hgl-ai#1662 slice 1): what makes a pass on one lane true of
        // another (architecture, SDKs, tools known only as present) is not verified, so
        // the label is part of every identity. Sharing across lanes is hgl-ai#1747.
        let tools: Vec<String> = lane
            .toolchains
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let text = serde_json::json!({
            // Earlier records did not verify the prepared tree.
            "v": 2,
            "trigger": trigger,
            "repo": job.repo,
            "head": job.head,
            "base": job.base,
            "recipe": recipe_rev,
            "steps": plan,
            "keep_going": job.keep_going,
            "cold": job.cold,
            "worktree": job.worktree,
            "platform": lane.platform,
            "arch": lane.arch,
            "lane": lane.label,
            "sdks": lane.sdks,
            "sdk_commits": lane.sdk_commits,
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

/// The admission record a successor saw when it accepted a job during drain.
/// A different leader on that same identity started while this job waited.
#[derive(Debug, Clone)]
pub(crate) struct HandoverCheck {
    pub previous: Option<String>,
}

impl HandoverCheck {
    pub fn newer(&self, leader: &str) -> bool {
        self.previous.as_deref() != Some(leader)
    }
}

/// The job being admitted.
#[derive(Debug, Clone)]
pub struct Me {
    pub id: String,
    pub label: String,
    /// How long its execution may take: its steps' time limits and a margin.
    pub budget: Duration,
    /// Only a job selected for execution may reserve or take over a record.
    pub has_slot: bool,
    pub(crate) handover: Option<HandoverCheck>,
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
    /// A leader's final summary kept under its own key ([`result_key`]).
    async fn result(&mut self, key: &str) -> Result<Option<Summary>, StoreError>;
    async fn put_result(&mut self, key: &str, s: &Summary) -> Result<(), StoreError>;
    /// The builder `label` is on the hub and serving.
    async fn live(&mut self, label: &str) -> Result<bool, StoreError>;
    /// The job now follows `leader`: keep that across its attempts ([`save_attached`])
    /// and show it.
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

/// `<record>.<leader>`: the leader's final summary, kept apart from the record so a
/// job that attached to it reads it even after another job has replaced the record.
pub fn result_key(record: &str, leader: &str) -> String {
    format!("{record}.{leader}")
}

fn judged(s: &Summary) -> bool {
    matches!(s.status, BuildStatus::Pass | BuildStatus::Fail)
}

fn decide(
    a: &Admission,
    me: &Me,
    policy: &Policy,
    now: DateTime<Utc>,
    attached: bool,
    gone: bool,
) -> Step {
    if a.leader == me.id {
        return Step::Lead;
    }
    if let Some(s) = &a.ended {
        if !s.builder_job
            || s.reused.is_some()
            || s.id != a.leader
            || !s
                .tree
                .as_deref()
                .is_some_and(|t| hgl_ai_proto::check_head(t).is_ok())
            || !s
                .checkout_sha
                .as_deref()
                .is_some_and(|t| hgl_ai_proto::check_head(t).is_ok())
            || (s.base.is_none() && s.checkout_sha != s.head)
            || (s.worktree && s.source_head.is_none())
        {
            return Step::Lead;
        }
        if judged(s) && attached {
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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Match {
    Hit(String, ReuseKind),
    /// Leader already visible on a miss. Its failure cannot answer this request.
    Miss(Option<String>),
}

/// Check a new delivery before assigning it a place in the lane. This read
/// grants no permission to run or publish. Admission checks again at claim.
pub(crate) async fn matching<H: Hub>(
    hub: &mut H,
    me: &Me,
    identity: &Identity,
    policy: &Policy,
) -> Result<Match, StoreError> {
    if !policy.dedupe {
        return Ok(Match::Miss(None));
    }
    let Some((a, _)) = hub.read(&identity.key()).await? else {
        return Ok(Match::Miss(None));
    };
    if a.identity != identity.as_str() || a.v != ADMISSION_VERSION {
        return Ok(Match::Miss(Some(a.leader)));
    }
    Ok(match decide(&a, me, policy, hub.now(), false, false) {
        Step::Lead => Match::Miss(Some(a.leader)),
        Step::Follow => Match::Hit(a.leader, ReuseKind::Attached),
        Step::Answer(how) => Match::Hit(a.leader, how),
    })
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

/// Admit `me` under `identity`. `Ok(None)` means cancellation or a subscriber
/// that now needs an execution slot. Its delivery must return to the inbox.
/// `attached`: the leader an earlier attempt of this job attached to
/// ([`restore_attached`]); its result still decides the job.
pub async fn admit<H: Hub>(
    hub: &mut H,
    me: &Me,
    identity: &Identity,
    policy: &Policy,
    attached: Option<String>,
    cancelled: impl Fn() -> bool,
) -> Result<Option<Outcome>, StoreError> {
    let key = identity.key();
    let mut conflicts = 0;
    // The leader followed, whether this attempt showed it, and how many reads in a row
    // its builder was missing.
    let mut followed: Option<String> = attached;
    let mut handover = me.handover.as_ref();
    let mut shown = false;
    let mut absent = 0;
    loop {
        // Following a leader consumes the intake observation, including
        // when the attachment came from the queue or a previous attempt.
        // Losing that leader must admit us afresh under BUILD-26.
        if followed.is_some() {
            handover = None;
        }
        let read = hub.read(&key).await?;
        // The leader it attached to is no longer the record's (it ended and another job
        // leads now, or the record was swept). Its failure still answers the job. Its
        // pass never does: how many runs of the identity followed it, and whether one of
        // them was judged, the record no longer shows, so a pass could be stale (BUILD-26
        // guarantee 2). The job is admitted afresh, as a new job would be (guarantee 3).
        if let Some(leader) = followed.clone()
            && read.as_ref().is_none_or(|(a, _)| a.leader != leader)
        {
            if let Some(s) = hub.result(&result_key(&key, &leader)).await?
                && s.status == BuildStatus::Fail
            {
                return Ok(Some(Outcome::Answer(Box::new(s), ReuseKind::Attached)));
            }
            followed = None;
        }
        let now = hub.now();
        let (step, revision) = match &read {
            None => (Step::Lead, 0),
            Some((a, _)) if a.identity != identity.as_str() || a.v != ADMISSION_VERSION => {
                tracing::warn!("admission record {key} holds another identity; not recorded");
                return Ok(Some(Outcome::Run(None)));
            }
            Some((a, revision)) => {
                let following = followed.as_ref() == Some(&a.leader);
                if !following {
                    absent = 0;
                }
                let gone = absent >= ABSENT_READS;
                // Before the first attachment, catch a leader that started
                // and ended between queue polls on the read fencing the CAS.
                let late = handover.is_some_and(|h| h.newer(&a.leader));
                (
                    decide(a, me, policy, now, following || late, gone),
                    *revision,
                )
            }
        };
        match step {
            Step::Lead if !me.has_slot => return Ok(None),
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
                if followed.as_deref() != Some(a.leader.as_str()) || !shown {
                    followed = Some(a.leader.clone());
                    shown = true;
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
        let bounded = crate::summary::bounded(s);
        // Its own key first: a follower finds it there once the record moves on.
        hub.put_result(&result_key(key, &s.id), &bounded).await?;
        a.ended = Some(Box::new(bounded));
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
    own.source_head = leader.source_head.clone();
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

#[derive(Serialize, Deserialize)]
struct Lead {
    key: String,
    recipe: u64,
}

#[derive(Serialize, Deserialize)]
struct Attached {
    key: String,
    leader: String,
}

fn write_json(file: &Path, v: &impl Serialize) -> std::io::Result<()> {
    let tmp = file.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(v).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, file)
}

/// A new execution attempt of the job in `dir` begins: what an earlier attempt led no
/// longer describes it (it may run another recipe, or not be admitted at all).
pub fn begin_attempt(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(dir.join(ADMISSION_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// This attempt leads record `key` under recipe revision `recipe`.
pub fn save_lead(dir: &Path, key: &str, recipe: u64) -> std::io::Result<()> {
    let lead = Lead {
        key: key.to_string(),
        recipe,
    };
    write_json(&dir.join(ADMISSION_FILE), &lead)
}

/// The record the execution that produced `s` led, if any. A judged result counts only
/// under the recipe revision its execution was admitted with; an unjudged end (not run,
/// stopped) answers no job and only frees the record, so it always ends it.
pub fn bound_lead(dir: &Path, s: &Summary) -> Option<String> {
    if s.reused.is_some() {
        return None;
    }
    let bytes = std::fs::read(dir.join(ADMISSION_FILE)).ok()?;
    let lead: Lead = serde_json::from_slice(&bytes).ok()?;
    (!judged(s) || s.recipe_rev == Some(lead.recipe)).then_some(lead.key)
}

/// This job attached to `leader` under record `key`.
pub fn save_attached(dir: &Path, key: &str, leader: &str) -> std::io::Result<()> {
    let a = Attached {
        key: key.to_string(),
        leader: leader.to_string(),
    };
    write_json(&dir.join(ATTACHED_FILE), &a)
}

/// The leader an earlier attempt of the job attached to under record `key`; none for
/// another identity.
pub fn restore_attached(dir: &Path, key: &str) -> Option<String> {
    let bytes = std::fs::read(dir.join(ATTACHED_FILE)).ok()?;
    let a: Attached = serde_json::from_slice(&bytes).ok()?;
    (a.key == key).then_some(a.leader)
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

    async fn result(&mut self, key: &str) -> Result<Option<Summary>, StoreError> {
        let Some(e) = self.bus.build_get(key).await? else {
            return Ok(None);
        };
        serde_json::from_slice(&e.value)
            .map(Some)
            .map_err(|err| StoreError::Other(format!("{key}: {err}")))
    }

    async fn put_result(&mut self, key: &str, s: &Summary) -> Result<(), StoreError> {
        let v = serde_json::to_vec(s).map_err(|e| StoreError::Other(e.to_string()))?;
        self.bus.build_put(key, &v).await?;
        Ok(())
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

/// Remove admission records and leader results the hub wrote more than `age` ago (the
/// builder sweep, [`ADMISSION_KEEP`]), except a record whose leader may still be running
/// (before its `until`).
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
        if !expired(&e.value, e.created, cutoff, now_secs) {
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

/// An entry written at `created` (Unix seconds) the sweep may remove.
fn expired(value: &[u8], created: i64, cutoff: i64, now_secs: i64) -> bool {
    if created >= cutoff {
        return false;
    }
    match serde_json::from_slice::<Admission>(value) {
        Ok(a) if a.ended.is_none() => {
            hgl_ai_proto::parse_stamp(&a.until).is_none_or(|until| until.timestamp() <= now_secs)
        }
        _ => true,
    }
}
#[cfg(test)]
pub(crate) mod tests;
