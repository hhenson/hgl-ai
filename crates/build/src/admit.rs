//! Builder admission (docs/build.md BUILD-26, hgl-ai#1662): identical non-gate jobs share
//! one execution. At inbox acceptance and again at claim, the lane reads the record
//! of the job's identity (`HGL_BUILD/completion.admit.<digest>`, builder-written only):
//! it runs as the leader, follows the leader still running, or answers from the leader's
//! recent pass. Every change of a record is a compare-and-set on the revision read, so
//! two builders racing on one identity run it once. Seats write nothing here: whatever
//! client sent the job, the builder that claims it decides.
//!
//! A pull request head (hgl-ai#2354): an author job of a pull request's head with no
//! base and a gate job whose own prepared checkout is that very head (its `base` an
//! ancestor) test the same tree. Both take the head's [`Identity`], so either kind
//! joins the other. Across kinds, and between gates, only a pass that ran every step
//! the trigger allows answers ([`answers_any_plan`]): it covers any path selection.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::build::{
    ADMISSION_VERSION, Admission, BuildJob, BuildStatus, ReuseKind, Reused, StepStatus, Summary,
    admission_key,
};
use serde::{Deserialize, Serialize};

use crate::store::StoreError;

/// How often a follower reads the record of the build it follows.
pub const FOLLOW_POLL: Duration = Duration::from_secs(5);
/// Beyond its leader's budget, how long the bound a following gate publishes on its
/// `running` verdict lasts (hgl-ai#2354): time to read its leader's end, at most one
/// [`FOLLOW_POLL`] after the leader's own bound, and to attach anew, answer or lead,
/// each of which publishes a fresh bound.
pub const ATTACHED_MARGIN: Duration = Duration::from_secs(5 * 60);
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
pub struct Identity {
    text: String,
    /// A pull request head's identity, shared by author and gate jobs (hgl-ai#2354):
    /// only there does a result answer the other kind, by [`answers_any_plan`].
    head: bool,
}

/// An author job of a pull request's exact head (hgl-ai#2354): no base, no explicit
/// steps or trigger, no worktree, stopping at the first failure as a gate does. It runs
/// every step the pull request trigger allows, each in full: with no base nothing is
/// compared, so no step is left out or narrowed by path.
fn pr_head_author(job: &BuildJob) -> bool {
    job.verdict.is_none()
        && !job.full
        && job.base.is_none()
        && job.issue > 0
        && job.steps.is_none()
        && job.worktree_trigger.is_none()
        && !job.worktree
        && job.source.is_none()
        && !job.keep_going
}

/// Admission runs before path selection. A base-dependent step may run, so neither
/// an author without a base nor a gate may share the head's base-free identity.
/// Ordinary requests with a pinned base already include it in their identity.
pub(crate) fn admission_plan<'a>(
    job: &BuildJob,
    recipe: &'a crate::Recipe,
    platform: hgl_ai_proto::build::Platform,
) -> Option<Vec<&'a crate::Step>> {
    let plan = recipe.plan(platform, job.steps.as_deref()).ok()?;
    if (job.verdict.is_some() || job.base.is_none()) && plan.iter().any(|s| s.requires_base()) {
        return None;
    }
    Some(plan)
}

/// A gate job that may join a pull request head's record (hgl-ai#2354): an ordinary
/// path-selected verdict on a `base` commit, the current recipe, no projected train base.
/// The caller proves its prepared checkout is the head itself ([`fast_forward_tree`]).
pub fn shares_head(job: &BuildJob) -> bool {
    job.verdict.is_some()
        && !job.full
        && !job.measurement
        && job.train_base.is_empty()
        && job.steps.is_none()
        && job.recipe_rev.is_none()
        && job.worktree_trigger.is_none()
        && !job.worktree
        && job.issue > 0
        && job
            .base
            .as_deref()
            .is_some_and(|b| hgl_ai_proto::check_head(b).is_ok())
}

/// The head's identity: everything a run of the exact head under the pull request
/// trigger depends on, with no base, trigger or kind in it.
fn pr_head(job: &BuildJob, recipe_rev: u64, plan: &[&str], lane: &LaneFacts) -> Option<Identity> {
    hgl_ai_proto::check_head(&job.head).ok()?;
    let text = serde_json::json!({
        // A pull request head shared by author and gate jobs (hgl-ai#2354).
        "v": 3,
        "pr_head": true,
        "repo": job.repo,
        "head": job.head,
        "recipe": recipe_rev,
        "steps": plan,
        "cold": job.cold,
        "platform": lane.platform,
        "arch": lane.arch,
        "lane": lane.label,
        "sdks": lane.sdks,
        "sdk_commits": lane.sdk_commits,
        "executor": lane.executor,
        "image": lane.image_digest,
        "tools": tools(lane),
    })
    .to_string();
    Some(Identity { text, head: true })
}

fn tools(lane: &LaneFacts) -> Vec<String> {
    lane.toolchains
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect()
}

/// The prepared checkout of a gate job is its head itself, so it tests the head's tree:
/// `HEAD` (read as `<commit> <tree>`) is `head`, `base` is its ancestor, the checkout
/// is clean, its index is that tree and every submodule is present at its commit. `git`
/// runs one Git command in the checkout; `None` when it could not run. The tree, or
/// `None` when any of that cannot be shown.
pub fn fast_forward_tree(
    head: &str,
    base: &str,
    prepared_base: Option<&str>,
    mut git: impl FnMut(&[&str]) -> Option<(bool, String)>,
) -> Option<String> {
    hgl_ai_proto::check_head(head).ok()?;
    hgl_ai_proto::check_head(base).ok()?;
    if prepared_base != Some(base) {
        return None;
    }
    let (ok, ids) = git(&[
        "--no-replace-objects",
        "show",
        "-s",
        "--no-show-signature",
        "--format=%H %T",
        "HEAD",
        "--",
    ])?;
    let mut fields = ids.trim_start_matches('\u{feff}').split_whitespace();
    let (Some(sha), Some(tree), None) = (fields.next(), fields.next(), fields.next()) else {
        return None;
    };
    if !ok || sha != head || hgl_ai_proto::check_head(tree).is_err() {
        return None;
    }
    let (ancestor, _) = git(&[
        "--no-replace-objects",
        "merge-base",
        "--is-ancestor",
        base,
        head,
    ])?;
    let (listed, status) = git(&[
        "--no-replace-objects",
        "status",
        "--porcelain",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ])?;
    let (written, index) = git(&["--no-replace-objects", "write-tree"])?;
    // A clean superproject may have skipped a submodule (update=none), as the
    // driver's input check knows: each must be present at its index commit.
    let (initialised, modules) =
        git(&["--no-replace-objects", "submodule", "status", "--recursive"])?;
    let modules_present = initialised
        && modules
            .trim_start_matches('\u{feff}')
            .lines()
            .all(|line| line.starts_with(' '));
    (ancestor
        && listed
        && status.trim().is_empty()
        && written
        && index.trim() == tree
        && modules_present)
        .then(|| tree.to_owned())
}

impl Identity {
    /// `None`: the job is not admitted (a gate build, which BUILD-15 dedupes by its
    /// verdict key, a fresh nightly or release suite, a train base, or a movable branch).
    /// A pull request head's author job takes the head's identity ([`Identity::gate`]).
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
        if pr_head_author(job) {
            return pr_head(job, recipe_rev, plan, lane);
        }
        // One lane only (hgl-ai#1662 slice 1): what makes a pass on one lane true of
        // another (architecture, SDKs, tools known only as present) is not verified, so
        // the label is part of every identity. Sharing across lanes is hgl-ai#1747.
        let tools = tools(lane);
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
        Some(Identity { text, head: false })
    }

    /// A gate job's identity (hgl-ai#2354): its head's, once [`fast_forward_tree`] has
    /// shown that its prepared checkout is that head. `None` for any other gate job.
    pub fn gate(job: &BuildJob, recipe_rev: u64, plan: &[&str], lane: &LaneFacts) -> Option<Self> {
        shares_head(job)
            .then(|| pr_head(job, recipe_rev, plan, lane))
            .flatten()
    }

    pub fn key(&self) -> String {
        admission_key(&self.text)
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// A pull request head's identity (hgl-ai#2354).
    pub fn is_head(&self) -> bool {
        self.head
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
    /// A gate job (hgl-ai#2354): only a pass that ran every step answers it.
    pub gate: bool,
    /// Its builder delivery: recorded when it leads, so only this delivery, unfenced by
    /// a handoff, ends the record (hgl-ai#2354).
    pub delivery: Option<u64>,
    /// A gate BUILD-15 vetoed (hgl-ai#2354): a failure of its tree is recorded, so it
    /// neither follows nor takes an answer. It leads, taking the record over by its
    /// revision, so its own result replaces whatever evidence the record held.
    pub fresh: bool,
    /// The `running` bound a gate last confirmed publishing before admission: it leaves
    /// before that lapses unless a later attachment confirms a new one (hgl-ai#2354).
    pub bound: Option<DateTime<Utc>>,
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
    /// No handoff has fenced build `leader`'s `delivery` on `label` (PC-11): the build
    /// was never moved, or moved to this very delivery. With no delivery known, only a
    /// build never moved.
    async fn owns(
        &mut self,
        leader: &str,
        label: &str,
        delivery: Option<u64>,
    ) -> Result<bool, StoreError>;
    /// The job now follows `leader` (a new leader, or its record renewed): keep that
    /// across its attempts ([`save_attached`]) and show it. A gate also publishes its
    /// `running` bound; a failed publication is tried again at the next read.
    async fn following(&mut self, leader: &Admission) -> Renewal;
    fn now(&self) -> DateTime<Utc>;
}

/// What a follower's attachment published (hgl-ai#2354).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Renewal {
    /// Nothing that expires (an author job).
    Unbounded,
    /// A gate's `running` verdict, valid until then: it must leave its leader before.
    Until(DateTime<Utc>),
    /// Not published: tried again at the next read.
    Failed,
}

impl From<()> for Renewal {
    fn from((): ()) -> Renewal {
        Renewal::Unbounded
    }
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

/// A gate's result (it merged onto a base).
fn gate_result(s: &Summary) -> bool {
    s.base.is_some() || s.base_sha.is_some()
}

/// Whether `s` is a pass of its exact head that answers any job of the head's identity
/// whatever its path selection (hgl-ai#2354): the checkout was the head, every planned
/// step ran in full and passed except those the trigger leaves out, and none chose its
/// tests by path. A fail, a stop or a partial plan answers no other kind of job.
pub fn answers_any_plan(s: &Summary) -> bool {
    s.status == BuildStatus::Pass
        && !s.narrowed()
        && s.checkout_sha.is_some()
        && s.checkout_sha == s.head
        && s.total_steps
            .is_some_and(|n| usize::try_from(n).is_ok_and(|n| n == s.steps.len()))
        && s.steps.iter().all(|st| {
            if st.trigger_skip.is_some() {
                st.status == StepStatus::Skipped
            } else {
                st.status == StepStatus::Pass && st.changed_paths.is_none()
            }
        })
}

/// Whether a result shared under a pull request head's identity crosses kinds: either
/// side is a gate (hgl-ai#2354). Other identities hold one kind of job (a `build run
/// --base` is no gate), and BUILD-26 applies as it is.
fn crosses(head: bool, s: &Summary, me: &Me) -> bool {
    head && (me.gate || gate_result(s))
}

/// What `s`, the ended leader of the record, may answer `me` with: anything judged
/// within one kind (BUILD-26), only [`answers_any_plan`] across kinds.
fn shareable(s: &Summary, me: &Me, head: bool) -> bool {
    if crosses(head, s, me) {
        answers_any_plan(s)
    } else {
        judged(s)
    }
}

fn decide(
    a: &Admission,
    me: &Me,
    head: bool,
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
        if shareable(s, me, head) && attached {
            return Step::Answer(ReuseKind::Attached);
        }
        let ended = s.ended_at.as_deref().and_then(hgl_ai_proto::parse_stamp);
        let recent = match (policy.reuse_pass, ended) {
            (Some(w), Some(at)) => chrono::Duration::from_std(w).is_ok_and(|w| now < at + w),
            _ => false,
        };
        return if s.status == BuildStatus::Pass && shareable(s, me, head) && recent {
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
    let step = decide(&a, me, identity.is_head(), policy, hub.now(), false, false);
    // Neither a fenced delivery's result nor a fenced delivery still running is a
    // leader (PC-11).
    if step != Step::Lead && !hub.owns(&a.leader, &a.label, a.delivery).await? {
        return Ok(Match::Miss(Some(a.leader)));
    }
    Ok(match step {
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
        delivery: me.delivery,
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
    // The leader and bound of the record last shown with a confirmed publication, and
    // the last bound a gate confirmed publishing.
    let mut shown: Option<(String, String)> = None;
    let mut bound: Option<DateTime<Utc>> = me.bound;
    let mut absent = 0;
    // When a following gate must leave its waits on the hub. A vetoed gate follows
    // nothing: its bound never cuts its takeover short, which would leave the record's
    // pass answering beside its own judgement.
    let leave = |bound: Option<DateTime<Utc>>| leave_by(bound).filter(|_| !me.fresh);
    loop {
        // Following a leader consumes the intake observation, including
        // when the attachment came from the queue or a previous attempt.
        // Losing that leader must admit us afresh under BUILD-26.
        if followed.is_some() {
            handover = None;
        }
        // A gate's waits on the hub end where its confirmed bound requires it to leave.
        let Some(read) = before(hub.now(), leave(bound), hub.read(&key)).await else {
            return Ok(lapsing(&key));
        };
        let read = read?;
        // The leader it attached to is no longer the record's (it ended and another job
        // leads now, or the record was swept). Its failure still answers the job. Its
        // pass never does: how many runs of the identity followed it, and whether one of
        // them was judged, the record no longer shows, so a pass could be stale (BUILD-26
        // guarantee 2). The job is admitted afresh, as a new job would be (guarantee 3).
        if let Some(leader) = followed.clone()
            && read.as_ref().is_none_or(|(a, _)| a.leader != leader)
        {
            // Between author jobs only: a gate's failure, or a failure a gate would
            // take, may lie outside the other's plan (hgl-ai#2354).
            let Some(result) = before(
                hub.now(),
                leave(bound),
                hub.result(&result_key(&key, &leader)),
            )
            .await
            else {
                return Ok(lapsing(&key));
            };
            if let Some(s) = result?
                && s.status == BuildStatus::Fail
                && !crosses(identity.is_head(), &s, me)
                && hub.owns(&leader, &s.host, None).await?
            {
                return Ok(Some(Outcome::Answer(Box::new(s), ReuseKind::Attached)));
            }
            followed = None;
        }
        let now = hub.now();
        let (mut step, revision) = match &read {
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
                    decide(
                        a,
                        me,
                        identity.is_head(),
                        policy,
                        now,
                        following || late,
                        gone,
                    ),
                    *revision,
                )
            }
        };
        // A delivery a handoff fenced leads nothing (PC-11): its result is no evidence,
        // and while it still runs nobody follows it. The record is taken over by its
        // revision.
        if let (Step::Answer(_) | Step::Follow, Some((a, _))) = (&step, &read)
            && !hub.owns(&a.leader, &a.label, a.delivery).await?
        {
            tracing::warn!(
                "admission record {key}: leader {} was moved; taken over",
                a.leader
            );
            step = Step::Lead;
        }
        if me.fresh {
            step = Step::Lead;
        }
        match step {
            Step::Lead if !me.has_slot => return Ok(None),
            Step::Lead => {
                if hub.write(&key, &lead(identity, me, now), revision).await? {
                    return Ok(Some(Outcome::Run(Some(key))));
                }
                conflicts += 1;
                if conflicts >= CONFLICTS {
                    // A vetoed gate that could not take the record over is retried: run
                    // unrecorded, it would leave the record's pass answering.
                    if me.fresh {
                        tracing::warn!("admission record {key} kept changing; retrying");
                        return Ok(None);
                    }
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
                followed = Some(a.leader.clone());
                // A new leader, or the same one renewed (a redelivery re-leads its
                // record): show and publish again until that is confirmed.
                let current = (a.leader.clone(), a.until.clone());
                if shown.as_ref() != Some(&current) {
                    // A renewal that does not return in time carries the gate no further.
                    let Some(renewal) = before(hub.now(), leave(bound), hub.following(a)).await
                    else {
                        return Ok(lapsing(&key));
                    };
                    match renewal {
                        Renewal::Failed => {}
                        Renewal::Unbounded => shown = Some(current),
                        Renewal::Until(b) => {
                            shown = Some(current);
                            bound = Some(b);
                        }
                    }
                }
                // A gate leaves before the bound it last confirmed could lapse unseen:
                // the next read comes a poll later (hgl-ai#2354). It then runs itself.
                // Read the time anew: the renewal may have waited.
                if leave(bound).is_some_and(|by| hub.now() >= by) {
                    return Ok(lapsing(&key));
                }
                // A stopped job starts no further hub read (hgl-ai#1699).
                if cancelled() {
                    return Ok(None);
                }
                let Some(live) = before(hub.now(), leave(bound), hub.live(&a.label)).await else {
                    return Ok(lapsing(&key));
                };
                absent = if live.unwrap_or(true) { 0 } else { absent + 1 };
                if cancelled() {
                    return Ok(None);
                }
                let polled = before(hub.now(), leave(bound), tokio::time::sleep(FOLLOW_POLL));
                if polled.await.is_none() {
                    return Ok(lapsing(&key));
                }
                if cancelled() {
                    return Ok(None);
                }
            }
        }
    }
}

/// When a gate whose `running` verdict holds `bound` must have left its admission
/// (hgl-ai#2354): two polls before, time to run and publish a new bound.
fn leave_by(bound: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    bound.map(|b| b - chrono::Duration::from_std(FOLLOW_POLL * 2).unwrap_or_default())
}

/// `fut`, unless the hub's clock (`now` as it starts) reaches `by` first: no hub read,
/// renewal or poll carries a following gate past the bound its verdict holds
/// (hgl-ai#2354). `None`: it must leave.
async fn before<T>(
    now: DateTime<Utc>,
    by: Option<DateTime<Utc>>,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    let Some(by) = by else {
        return Some(fut.await);
    };
    let left = (by - now).to_std().ok().filter(|d| !d.is_zero())?;
    tokio::time::timeout(left, fut).await.ok()
}

/// A gate leaving its admission before its `running` bound lapses: it runs itself.
fn lapsing(key: &str) -> Option<Outcome> {
    tracing::warn!("admission record {key}: its running bound would lapse; leaving");
    Some(Outcome::Run(None))
}

/// Record the leader's final summary in the record it leads (`key`). Nothing when
/// another job has taken the record over. `Err`: try again.
pub async fn conclude<H: Hub>(hub: &mut H, key: &str, s: &Summary) -> Result<(), StoreError> {
    conclude_as(hub, key, s, None).await
}

/// [`conclude`] by builder delivery `delivery`: only the delivery the record names,
/// while no handoff has fenced it (PC-11). A fenced writer's result ends nothing.
pub async fn conclude_as<H: Hub>(
    hub: &mut H,
    key: &str,
    s: &Summary,
    delivery: Option<u64>,
) -> Result<(), StoreError> {
    for _ in 0..CONFLICTS {
        let Some((mut a, revision)) = hub.read(key).await? else {
            return Ok(());
        };
        if a.leader != s.id || a.ended.is_some() || a.delivery != delivery {
            return Ok(());
        }
        if !hub.owns(&a.leader, &a.label, delivery).await? {
            tracing::warn!("admission record {key}: {} was moved; not concluded", s.id);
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

/// The bound a gate attached at `now` publishes on its `running` verdict: the
/// execution `budget` the leader's record also holds, and [`ATTACHED_MARGIN`].
pub fn attached_until(budget: Duration, now: DateTime<Utc>) -> DateTime<Utc> {
    now + chrono::Duration::from_std(budget + ATTACHED_MARGIN).unwrap_or(chrono::Duration::days(1))
}

/// Release the record `key` that this execution led once it can no longer stand for it
/// (a gate's retry checkout that is not its head, hgl-ai#2354): the binding in `dir` is
/// cleared and the record ends with `ended`, unjudged, so its followers run. `true`
/// when either happened, so this execution's later result ends no record with a
/// judgement; `false` when neither did, and the execution must not judge.
pub async fn release_lead<H: Hub>(
    hub: &mut H,
    dir: &Path,
    key: &str,
    ended: &Summary,
    delivery: Option<u64>,
) -> bool {
    debug_assert!(!judged(ended));
    let cleared = begin_attempt(dir)
        .inspect_err(|e| tracing::warn!("{}: clearing its admission: {e}", ended.id))
        .is_ok();
    // `Ok` also when the record is not this delivery's any more: publication could not
    // end it either.
    let concluded = conclude_as(hub, key, ended, delivery)
        .await
        .inspect_err(|e| tracing::warn!("{}: ending admission {key}: {e}", ended.id))
        .is_ok();
    cleared || concluded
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
    // The base this job asked for is its own: a gate's merge base never describes an
    // author job with none (`reused.from` names the gate).
    if own.base == leader.base {
        own.base_sha = leader.base_sha.clone();
        own.base_tree = leader.base_tree.clone();
    }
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

/// A gate job answered from its head's leader (hgl-ai#2354): `own` (its running summary)
/// takes the leader's steps and result, and keeps the merge it prepared itself: `base_sha`
/// and the `tree` [`fast_forward_tree`] proved. `None` unless the leader's pass ran every
/// step of that same head and tree: the gate then runs.
pub fn gate_answer(
    own: Summary,
    leader: &Summary,
    how: ReuseKind,
    now: DateTime<Utc>,
    base_sha: Option<String>,
    tree: &str,
) -> Option<Summary> {
    if !answers_any_plan(leader)
        || leader.head != own.head
        || leader.tree.as_deref() != Some(tree)
        || base_sha.is_none()
        || base_sha != own.base
    {
        return None;
    }
    let mut s = answer(own, leader, how, now);
    // The leader's base tree describes this merge only for the same base commit.
    if s.base_sha != base_sha {
        s.base_tree = None;
    }
    s.base_sha = base_sha;
    s.tree = Some(tree.to_owned());
    Some(s)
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
    Fut: std::future::Future,
    Fut::Output: Into<Renewal>,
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

    async fn owns(
        &mut self,
        leader: &str,
        label: &str,
        delivery: Option<u64>,
    ) -> Result<bool, StoreError> {
        Ok(crate::request::movement(self.bus, leader)
            .await?
            .is_none_or(|m| delivery.is_some_and(|seq| m.owns_generation(label, seq))))
    }

    async fn live(&mut self, label: &str) -> Result<bool, StoreError> {
        Ok(self
            .bus
            .builders()
            .await?
            .iter()
            .any(|b| b.label == label && b.power.awake() && b.state != "retired"))
    }

    async fn following(&mut self, leader: &Admission) -> Renewal {
        (self.show)(leader.clone()).await.into()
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
mod head_tests;
#[cfg(test)]
pub(crate) mod tests;
