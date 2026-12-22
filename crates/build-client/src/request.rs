//! Sending a `build` job to a builder (BUILD-6): choosing a builder of the platform, the
//! queued summary on the hub, and the note. `build run --platform` and the merge gate's
//! gate builds (BUILD-15) send through here.

mod base;
pub use base::{DefaultBase, NO_BASE, admit_base, parse_default_head, wants_base};
mod load;
pub use load::{Load, Queued, automatic, committed, live_builders, load, queue_depth};
use std::collections::BTreeSet;

use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{
    BUILD_VERSION, BuildJob, BuildStatus, BuilderRecord, ChangeSlot, Platform, Summary, Tests,
};
pub use hgl_ai_proto::build::{BuildMove, move_key};
use hgl_ai_proto::{Kind, Note, Seat, utc_now_stamp};

use crate::recipe::{Need, Recipe};
use crate::store::{self, StoreError};

/// Recovery cursor saved before the run CAS. Only a matching committed
/// handoff makes this envelope evidence of an outstanding replacement.
pub const REOFFER_PENDING: &str = "reoffer.pending";

#[derive(serde::Serialize, serde::Deserialize)]
pub struct PendingReoffer {
    pub id: String,
    pub revision: u64,
    pub through: u64,
    pub from: String,
    pub note: Note,
}

impl PendingReoffer {
    pub fn matches(&self, m: &BuildMove) -> bool {
        self.id == m.job.id
            && self.through == m.through
            && m.from.as_ref() == Some(&self.from)
            && m.to
                .as_deref()
                .and_then(|to| hgl_ai_proto::build::builder_inbox(to).ok())
                .as_ref()
                == Some(&self.note.recipient)
            && self.note.kind == Kind::Build
            && !m.job.worktree
            && m.job.check(&self.note).is_ok()
            && serde_json::from_str(&self.note.body).ok().as_ref() == Some(&m.job)
    }
}

/// A delivery must describe the same queued request on its current owner.
pub fn matches_queued(s: &Summary, job: &BuildJob, label: &str) -> bool {
    s.builder_job
        && s.status == BuildStatus::Queued
        && s.id == job.id
        && s.host == label
        && s.repo == job.repo
        && s.head.as_ref() == Some(&job.head)
        && s.base == job.base
        && s.requester.as_ref() == Some(&job.requester)
        && s.issue == (job.issue > 0).then_some(job.issue)
}

/// The run CAS fences the old writer and records the destination before it can
/// be dispatched. The journal keeps that fence when later summaries are trimmed.
pub async fn movement(bus: &Bus, id: &str) -> Result<Option<BuildMove>, StoreError> {
    Ok(bus.build_movement(id).await?)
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
/// reachable one, else any active one. A draining lane queues work as a last resort.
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
    // A drain can mask a comparison lane's state. It still requires an explicit label.
    c.retain(|b| b.state == "active" || (b.state == "draining" && b.image_digest.is_none()));
    c.sort_by_key(|b| {
        (
            b.state == "draining",
            !b.ready(),
            !change.is_some_and(|slot| b.change_slots.contains(slot)),
            !b.reachable,
            b.busy * 1000 / b.slots.max(1),
            b.label.clone(),
        )
    });
    c.first().map(|b| (*b).clone())
}

/// Why `chosen` of `builders` was given a job, for the submitter to print (hgl-ai#1928).
pub fn why(
    builders: &[BuilderRecord],
    chosen: &BuilderRecord,
    label: Option<&str>,
    change: Option<&ChangeSlot>,
) -> String {
    let holds = |b: &BuilderRecord| change.is_some_and(|slot| b.change_slots.contains(slot));
    let kind = if label.is_some() {
        "explicit choice"
    } else if chosen.state == "draining" {
        "queue fallback, no active builder can serve it and this one is draining"
    } else if chosen.ready() {
        "free capacity"
    } else {
        "queue fallback, no eligible builder can start now"
    };
    let mut why = format!("{kind}, load {}/{}", chosen.busy, chosen.slots);
    if holds(chosen) {
        why.push_str("; holds the change's build slot");
    } else if label.is_none()
        && let Some(holder) = builders.iter().find(|b| {
            b.platform == chosen.platform && b.state == "active" && !b.ready() && holds(b)
        })
    {
        why.push_str(&format!("; slot holder {} cannot start now", holder.label));
    }
    why
}

/// What a step says when its builder has no `[builder.sdk]` key `name`; [`missing_sdk`]
/// reads it back.
pub fn missing_sdk_reason(name: &str) -> String {
    format!("needs sdk:{name}: set its prefix in [builder.sdk] of this host")
}

/// What a step says when a local run (not a builder job) has no SDK key `name`;
/// [`missing_sdk`] does not read it back.
pub fn missing_sdk_local_reason(name: &str) -> String {
    format!(
        "needs sdk:{name}: send the build to a builder (`--platform PLATFORM` or `hgl-ai build gate`)"
    )
}

/// Check the numeric release tag used by both checkout and retry selection.
pub fn hgraph_release(tag: &str) -> bool {
    tag.len() <= 64
        && tag.split('.').count() == 3
        && tag
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

const MISSING_TAG: &str = "read-only SDK cache lacks tag ";

/// The cache miss reason the builder includes in its SDK refusal.
pub fn missing_tag_reason(tag: &str) -> String {
    format!("{MISSING_TAG}{tag}")
}

/// The driver reports selection failures before any step runs. The same
/// build-level reason also reaches gate clients through the verdict alone.
pub fn missing_hgraph_tag(reason: &str) -> Option<&str> {
    let tag = reason
        .strip_prefix("sdk:hgraph-sdks: ")?
        .strip_prefix(MISSING_TAG)?;
    hgraph_release(tag).then_some(tag)
}

/// A tag-specific retry needs a verified installation or a provisioner.
pub fn serves_hgraph_tag(b: &BuilderRecord, tag: &str) -> bool {
    b.provisions.contains("hgraph-sdks")
        || b.hgraph_sdk_tags
            .as_ref()
            .is_some_and(|tags| tags.contains(tag))
}

/// The SDK key named by a missing prefix or tag.
pub fn missing_sdk(reason: &str) -> Option<&str> {
    if missing_hgraph_tag(reason).is_some() {
        return Some("hgraph-sdks");
    }
    let rest = reason.strip_prefix("needs sdk:")?;
    let (name, hint) = rest.split_once(':')?;
    (hint
        .trim_start()
        .starts_with("set its prefix in [builder.sdk]")
        && Need::parse(&format!("sdk:{name}")).is_ok())
    .then_some(name)
}

/// SDK keys missing during build preparation or in a not-run step.
pub fn summary_missing_sdks(s: &Summary) -> BTreeSet<String> {
    if s.status != BuildStatus::NotRun {
        return BTreeSet::new();
    }
    s.steps
        .iter()
        .filter(|st| st.status == hgl_ai_proto::build::StepStatus::NotRun)
        .filter_map(|st| st.reason.as_deref())
        .chain(s.reason.as_deref())
        .filter_map(missing_sdk)
        .map(str::to_owned)
        .collect()
}

/// The `[builder.sdk]` keys a job's steps need on one platform (hgl-ai#1690), from the
/// plan its builder will make: its step selection, its trigger's `on` exclusions and the
/// earlier steps a running step needs. `hard`: keys of steps that run whatever the change
/// touches. `soft`: keys only of steps a pull request's path filter may select, which the
/// sender cannot compare; a builder that lacks one is placed on, preferred last.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SdkNeeds {
    pub hard: BTreeSet<String>,
    pub soft: BTreeSet<String>,
}

impl SdkNeeds {
    /// Every key the job may need.
    pub fn all(&self) -> BTreeSet<String> {
        self.hard.union(&self.soft).cloned().collect()
    }
}

/// The [`SdkNeeds`] of `job` on `platform` under `recipe`. A step selection the recipe
/// refuses needs nothing: the builder refuses the job itself.
pub fn sdk_needs(recipe: &Recipe, platform: Platform, job: &BuildJob) -> SdkNeeds {
    use hgl_ai_proto::build::StepSelection;
    let Ok(steps) = recipe.plan(platform, job.steps.as_deref()) else {
        return SdkNeeds::default();
    };
    let trigger = crate::selection::job_trigger(job, None);
    let keys = |trigger: &crate::selection::Trigger, paths: StepSelection| -> BTreeSet<String> {
        crate::selection::plan_by(steps.clone(), trigger, |_| paths)
            .into_iter()
            .filter(|(_, plan)| !plan.is_skipped())
            .flat_map(|(step, _)| step.needs())
            .filter_map(|need| match need {
                Need::Sdk(name) => Some(name),
                _ => None,
            })
            .collect()
    };
    let mut hard = keys(&trigger, StepSelection::Unrelated);
    let mut maybe = keys(&trigger, StepSelection::Matched);
    // A pull request that changes a release path runs the nightly's steps (hgl-ai#2441),
    // which the sender cannot tell: either plan may run, so only what both need is hard.
    if recipe.release.is_some() && matches!(trigger, crate::selection::Trigger::PullRequest { .. })
    {
        let nightly = crate::selection::Trigger::Nightly;
        maybe.extend(keys(&nightly, StepSelection::Matched));
        let both = keys(&nightly, StepSelection::Unrelated);
        maybe.extend(hard.iter().cloned());
        hard.retain(|k| both.contains(k));
    }
    let soft = maybe.difference(&hard).cloned().collect();
    SdkNeeds { hard, soft }
}

/// Whether `b` advertises every key of `needs`; `None` for a builder that does not report
/// its keys.
pub fn serves(b: &BuilderRecord, needs: &BTreeSet<String>) -> Option<bool> {
    b.sdks
        .as_ref()
        .map(|have| needs.difference(have).all(|key| b.provisions.contains(key)))
}

/// [`choose`] among the builders that can serve `needs` (hgl-ai#1690): those advertising
/// every key first, then those advertising the hard keys, then those that report no keys.
/// Without a `label`, one advertising the hard keys that can start now comes before one
/// with every key that cannot (hgl-ai#1928).
/// `Err` refuses the job, naming the missing hard keys, when every builder [`choose`] could
/// take advertises lacking one.
pub fn choose_serving(
    builders: &[BuilderRecord],
    platform: Platform,
    label: Option<&str>,
    change: Option<&ChangeSlot>,
    needs: &SdkNeeds,
) -> Result<Option<BuilderRecord>, String> {
    let all = needs.all();
    if all.is_empty() {
        return Ok(choose(builders, platform, label, change));
    }
    let tiers: [&dyn Fn(&BuilderRecord) -> bool; 3] = [
        &|b| serves(b, &all) == Some(true),
        &|b| serves(b, &needs.hard) == Some(true),
        &|b| b.sdks.is_none(),
    ];
    if label.is_none() {
        for tier in &tiers[..2] {
            let c: Vec<_> = builders
                .iter()
                .filter(|b| b.ready() && tier(b))
                .cloned()
                .collect();
            if let Some(b) = choose(&c, platform, None, change) {
                return Ok(Some(b));
            }
        }
    }
    let mut draining = None;
    for tier in tiers {
        let c: Vec<_> = builders.iter().filter(|b| tier(b)).cloned().collect();
        if let Some(b) = choose(&c, platform, label, change) {
            if b.state != "draining" {
                return Ok(Some(b));
            }
            draining.get_or_insert(b);
        }
    }
    if draining.is_some() {
        return Ok(draining);
    }
    if choose(builders, platform, label, change).is_none() {
        return Ok(None);
    }
    Err(sdk_refusal(builders, platform, label, &needs.hard))
}

/// Why no builder of `platform` (or `label`) can take a job needing `needs`.
fn sdk_refusal(
    builders: &[BuilderRecord],
    platform: Platform,
    label: Option<&str>,
    needs: &BTreeSet<String>,
) -> String {
    let lacking: Vec<String> = builders
        .iter()
        .filter(|b| b.platform == platform && b.state != "retired")
        .filter(|b| label.is_none_or(|l| b.label == l))
        .filter_map(|b| {
            let have = b.sdks.as_ref()?;
            let missing: Vec<_> = needs
                .difference(have)
                .filter(|n| !b.provisions.contains(*n))
                .map(|n| format!("sdk:{n}"))
                .collect();
            (!missing.is_empty()).then(|| format!("{} lacks {}", b.label, missing.join(", ")))
        })
        .collect();
    let needs: Vec<_> = needs.iter().map(|n| format!("sdk:{n}")).collect();
    format!(
        "no {platform} builder{} advertises {} in [builder.sdk] ({})",
        label.map(|l| format!(" {l}")).unwrap_or_default(),
        needs.join(", "),
        lacking.join("; ")
    )
}

/// Automatic placement needs a nonempty plan. Include every potentially
/// matched path, but not steps excluded by the trigger.
fn runnable(recipe: &Recipe, job: &BuildJob, b: &BuilderRecord) -> bool {
    use hgl_ai_proto::build::StepSelection;
    if job.measurement && !b.measurement_jobs || !job.train_base.is_empty() && !b.projected_bases {
        return false;
    }
    let Ok(steps) = recipe.plan(b.platform, job.steps.as_deref()) else {
        return false;
    };
    let trigger = crate::selection::job_trigger(job, None);
    let plan = crate::selection::plan_by(steps, &trigger, |_| StepSelection::Matched);
    let mut any = false;
    for (step, selected) in plan {
        if selected.is_skipped() {
            continue;
        }
        any = true;
        if step
            .needs()
            .iter()
            .any(|n| matches!(n, Need::Tool(t) if b.missing_toolchains.contains(t)))
        {
            return false;
        }
    }
    any
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Coverage {
    All,
    Hard,
    Unknown,
}

fn coverage(recipe: &Recipe, job: &BuildJob, b: &BuilderRecord) -> Option<Coverage> {
    if !runnable(recipe, job, b) {
        return None;
    }
    let needs = sdk_needs(recipe, b.platform, job);
    let all = needs.all();
    if all.is_empty() || serves(b, &all) == Some(true) {
        return Some(Coverage::All);
    }
    match serves(b, &needs.hard) {
        Some(true) => Some(Coverage::Hard),
        None => Some(Coverage::Unknown),
        Some(false) => None,
    }
}

/// Only re-offer a queued request to a peer known to cover all its SDKs.
/// In particular a handoff must not undo an SDK retry.
pub fn eligible(recipe: &Recipe, job: &BuildJob, b: &BuilderRecord) -> bool {
    coverage(recipe, job, b) == Some(Coverage::All)
}

/// Non-gating jobs can choose across platforms. A warm cache only breaks
/// ties at the same fraction of occupied slots.
pub fn least_loaded<'a>(
    builders: &'a [BuilderRecord],
    recipe: &Recipe,
    job: &BuildJob,
    change: Option<&ChangeSlot>,
) -> Option<&'a BuilderRecord> {
    builders
        .iter()
        .filter(|b| {
            b.power.awake()
                && b.reachable
                && (b.state == "active" || b.state == "draining" && b.image_digest.is_none())
        })
        .filter_map(|b| coverage(recipe, job, b).map(|sdk| (b, sdk)))
        .min_by_key(|(b, sdk)| {
            (
                b.state == "draining",
                !b.ready(),
                b.takeover_pending,
                *sdk,
                u64::from(b.busy) * (1 << 32) / u64::from(b.slots.max(1)),
                !change.is_some_and(|slot| b.change_slots.contains(slot)),
                &b.label,
            )
        })
        .map(|(b, _)| b)
}

/// The SDK keys a finished build's own plan selected (hgl-ai#1690 r22): those of every
/// step of `recipe` it did not skip by trigger or path, and every key it reports missing.
/// Its builder compared the paths the sender could not, so a retry knows what will run.
pub fn summary_sdk_needs(recipe: &Recipe, s: &Summary) -> BTreeSet<String> {
    use hgl_ai_proto::build::StepSelection;
    let mut keys = summary_missing_sdks(s);
    for st in &s.steps {
        if st.trigger_skip.is_some() || st.selection == Some(StepSelection::Unrelated) {
            continue;
        }
        let Some(step) = recipe.steps.iter().find(|step| step.name == st.name) else {
            continue;
        };
        keys.extend(step.needs().into_iter().filter_map(|need| match need {
            Need::Sdk(name) => Some(name),
            _ => None,
        }));
    }
    keys
}

/// `needs` for the one retry of a build that did not run for a missing SDK: every key
/// `selected` (from [`summary_sdk_needs`]) becomes hard.
pub fn retry_needs(needs: &SdkNeeds, selected: &BTreeSet<String>) -> SdkNeeds {
    SdkNeeds {
        hard: needs.hard.union(selected).cloned().collect(),
        soft: needs.soft.difference(selected).cloned().collect(),
    }
}

/// The builder to retry a finished build on, once (hgl-ai#1690): when it did not run for a
/// missing `[builder.sdk]` key, another builder that advertises every key of the steps the
/// build selected and the job's hard `needs`. Builders that do not report their keys are
/// not retried on.
pub fn reroute(
    builders: &[BuilderRecord],
    recipe: &Recipe,
    done: &Summary,
    platform: Platform,
    change: Option<&ChangeSlot>,
    needs: &SdkNeeds,
) -> Option<BuilderRecord> {
    if summary_missing_sdks(done).is_empty() {
        return None;
    }
    let mut selected = summary_sdk_needs(recipe, done);
    // Preparation can fail before the builder records its path selection.
    if done.steps.is_empty() {
        selected.extend(needs.all());
    }
    let needs = retry_needs(needs, &selected);
    let tag = done.reason.as_deref().and_then(missing_hgraph_tag);
    let c: Vec<_> = builders
        .iter()
        .filter(|b| b.label != done.host && serves(b, &needs.hard) == Some(true))
        .filter(|b| tag.is_none_or(|tag| serves_hgraph_tag(b, tag)))
        .cloned()
        .collect();
    choose_serving(&c, platform, None, change, &needs)
        .ok()
        .flatten()
}

/// The summary of a job sent and not started, as `build status` shows it until the builder
/// takes it.
pub fn queued(job: &BuildJob, b: &BuilderRecord) -> Summary {
    Summary {
        reused: None,
        builder_job: true,
        slot: None,
        worktree: job.worktree,
        reoffered_from: None,
        queued_ms: None,
        queue_position: None,
        attempt: None,
        previous_attempts: Vec::new(),
        source_head: None,
        checkout_sha: None,
        tree: None,
        v: BUILD_VERSION,
        id: job.id.clone(),
        repo: job.repo.clone(),
        head: Some(job.head.clone()),
        base: job.base.clone(),
        base_sha: None,
        base_tree: None,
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
        admission: None,
    }
}

/// Carry measurements across a change of owner. The destination starts
/// with a clean queue record, never the source's checkout or verdict inputs.
pub fn handoff(job: &BuildJob, dest: &BuilderRecord, source: &Summary) -> Summary {
    let mut next = queued(job, dest);
    if source.status == BuildStatus::Queued
        && source.steps.is_empty()
        && source
            .previous_attempts
            .last()
            .is_some_and(|a| a.number.checked_add(1) == source.attempt)
    {
        // A second move before the replacement claimed its slot does not
        // represent another execution.
        next.attempt = source.attempt;
        next.previous_attempts.clone_from(&source.previous_attempts);
    } else if source.attempt.is_some() {
        let now = next.started_at.clone();
        crate::summary::next_attempt(&mut next, source, &now);
    }
    crate::summary::bounded(&next)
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
    note_to(sender, b.inbox.clone(), job)
}

/// Reconstruct a recorded request even after the builder's heartbeat expires.
pub fn note_to(sender: Seat, inbox: Seat, job: &BuildJob) -> Result<Note, StoreError> {
    let body = serde_json::to_string(job).map_err(|e| StoreError::Other(e.to_string()))?;
    let mut n = Note::new(sender, inbox, Kind::Build, body);
    n.repo = Some(job.repo.clone());
    n.head = Some(job.head.clone());
    n.base = job.base.clone();
    n.issue = job.issue;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::build::{StepStatus, StepSummary};

    #[test]
    fn checkout_tag_miss_retries_only_on_a_matching_peer_or_provisioner() {
        let mut original = builder("original", 0, Some(&["hgraph-sdks", "hgraph-deps"]));
        original.hgraph_sdk_tags = Some(keys(&["1.2.3"]));
        let done = crate::summary::not_run(
            queued(&job(), &original),
            format!("sdk:hgraph-sdks: {}", missing_tag_reason("1.2.4")),
        );
        assert!(done.steps.is_empty());
        assert_eq!(summary_missing_sdks(&done), keys(&["hgraph-sdks"]));
        assert_eq!(
            missing_hgraph_tag(&done.not_run_reason().unwrap()),
            Some("1.2.4")
        );
        assert_eq!(
            missing_hgraph_tag("sdk:hgraph-sdks: read-only SDK cache lacks tag ../x"),
            None
        );
        let mut peer = original.clone();
        peer.label = "other".into();
        let retry = |peer: BuilderRecord| {
            reroute(
                &[original.clone(), peer],
                &recipe(),
                &done,
                Platform::Macos,
                None,
                &needs(&["hgraph-sdks", "hgraph-deps"], &[]),
            )
            .map(|b| b.label)
        };
        assert_eq!(retry(peer.clone()), None);
        peer.hgraph_sdk_tags = None;
        assert_eq!(retry(peer.clone()), None);
        peer.hgraph_sdk_tags = Some(keys(&["1.2.4"]));
        assert_eq!(retry(peer.clone()).as_deref(), Some("other"));
        let mut complete = peer.clone();
        complete.label = "complete".into();
        complete.busy = complete.slots;
        complete.sdks.as_mut().unwrap().insert("runtime".into());
        let selected = reroute(
            &[peer.clone(), complete],
            &recipe(),
            &done,
            Platform::Macos,
            None,
            &needs(&["hgraph-sdks"], &["hgraph-deps", "runtime"]),
        );
        assert_eq!(selected.unwrap().label, "complete");
        peer.hgraph_sdk_tags = Some(keys(&[]));
        peer.provisions = keys(&["hgraph-sdks", "hgraph-deps"]);
        assert_eq!(retry(peer).as_deref(), Some("other"));
    }

    #[test]
    fn a_provisioner_can_take_a_cold_job() {
        let mut b = builder("cold", 0, Some(&[]));
        let needs = SdkNeeds {
            hard: ["hgraph-sdks".into(), "hgraph-deps".into()].into(),
            soft: Default::default(),
        };
        b.provisions = needs.hard.clone();
        assert_eq!(
            choose_serving(&[b], Platform::Macos, None, None, &needs)
                .unwrap()
                .unwrap()
                .label,
            "cold"
        );
    }

    fn builder(label: &str, busy: u32, sdks: Option<&[&str]>) -> BuilderRecord {
        let mut b: BuilderRecord = serde_json::from_value(serde_json::json!({
            "label": label,
            "inbox": format!("builder-{label}"),
            "platform": "macos",
            "executor": "local",
            "reachable": true,
            "state": "active",
            "slots": 4,
            "busy": busy,
            "updated_at": "20261211T000000Z"
        }))
        .unwrap();
        b.sdks = sdks.map(|keys| keys.iter().map(|k| k.to_string()).collect());
        b
    }

    /// A Core-like recipe: an unconditional step, an SDK step a pull request's path filter
    /// selects, a main/release-only SDK step, an SDK step another step depends on, and a
    /// Linux-only one.
    fn recipe() -> Recipe {
        Recipe::parse(
            r#"
repo = "hgl_core"
[[step]]
name = "unit"
run = "true"
[[step]]
name = "compiler"
run = "true"
platforms = ["macos"]
paths = ["src/**"]
needs = ["sdk:hgraph-sdks", "tool:cmake"]
[[step]]
name = "release-pack"
run = "true"
on = ["main", "release"]
needs = ["sdk:signing"]
[[step]]
name = "runtime"
run = "true"
paths = ["runtime/**"]
needs = ["sdk:runtime"]
[[step]]
name = "smoke"
run = "true"
needs = ["step:runtime"]
[[step]]
name = "linux-only"
run = "true"
platforms = ["linux"]
needs = ["sdk:linux-sdk"]
"#,
        )
        .unwrap()
    }

    fn keys(k: &[&str]) -> BTreeSet<String> {
        k.iter().map(|k| k.to_string()).collect()
    }

    fn needs(hard: &[&str], soft: &[&str]) -> SdkNeeds {
        SdkNeeds {
            hard: keys(hard),
            soft: keys(soft),
        }
    }

    fn job() -> BuildJob {
        BuildJob {
            measurement: false,
            worktree_trigger: None,
            at_ready: false,
            train_base: Vec::new(),
            v: BUILD_VERSION,
            id: "20261211-043446-ddf991".into(),
            repo: "hgl_core".into(),
            head: "1".repeat(40),
            base: None,
            issue: 0,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: None,
            full: false,
            reply_to: hgl_ai_proto::build::reply_seat("20261211-043446-ddf991").unwrap(),
            notify: None,
            requester: "w48".into(),
        }
    }

    #[test]
    fn a_measurement_needs_an_explicit_capability_for_placement_and_reoffer() {
        let recipe =
            Recipe::parse("repo = 'hgl_core'\n[[step]]\nname = 'unit'\nrun = 'true'").unwrap();
        let legacy = builder("legacy", 0, None);
        let mut current = builder("current", 1, None);
        current.measurement_jobs = true;
        let mut j = job();
        assert!(eligible(&recipe, &j, &legacy));
        j.measurement = true;
        j.v = hgl_ai_proto::build::MEASUREMENT_BUILD_VERSION;
        assert!(!eligible(&recipe, &j, &legacy));
        assert!(eligible(&recipe, &j, &current));
        assert!(least_loaded(std::slice::from_ref(&legacy), &recipe, &j, None).is_none());
        let lanes = [legacy, current];
        assert_eq!(
            least_loaded(&lanes, &recipe, &j, None).unwrap().label,
            "current"
        );
    }

    #[test]
    fn explicit_jobs_ignore_paths_and_never_give_a_gate_verdict() {
        use hgl_ai_proto::build::{EXPLICIT_BUILD_VERSION, Trigger};
        let recipe = Recipe::parse(
            r#"
repo = "hgl_core"
[[step]]
name = "integration"
on = ["nightly", "release"]
paths = ["src/**"]
needs = ["sdk:suite"]
run = "true"
[[step]]
name = "unit"
needs = ["sdk:unit"]
run = "true"
"#,
        )
        .unwrap();
        let b = builder("test", 0, None);
        let mut j = job();
        let sender = Seat::new("w48").unwrap();
        let check = |j: &BuildJob| j.check(&note(sender.clone(), &b, j).unwrap());
        let hard = |j: &BuildJob| sdk_needs(&recipe, b.platform, j).hard;
        assert_eq!(hard(&j), keys(&["unit"]));
        j.recipe_rev = Some(19);
        j.v = EXPLICIT_BUILD_VERSION;
        for trigger in [Trigger::Nightly, Trigger::ReleaseTag] {
            j.worktree_trigger = Some(trigger);
            check(&j).unwrap();
            assert_eq!(hard(&j), keys(&["suite", "unit"]));
            assert_eq!(j.verdict_key(19), None);
            let mut bad = j.clone();
            bad.steps = Some(vec!["unit".into()]);
            assert!(check(&bad).is_err());
            bad = j.clone();
            bad.recipe_rev = None;
            assert!(check(&bad).is_err());
            bad = j.clone();
            bad.notify = Some(sender.clone());
            assert!(check(&bad).is_err());
        }
        j.issue = 42;
        j.worktree_trigger = Some(Trigger::Manual);
        assert!(check(&j).is_err());
        j.steps = Some(vec!["integration".into()]);
        check(&j).unwrap();
        assert_eq!(hard(&j), keys(&["suite"]));
        j.verdict = Some("mac".into());
        j.base = Some("2".repeat(40));
        assert!(check(&j).is_err());
        assert!(j.verdict_key(19).is_none());
    }

    #[test]
    fn iteration_picks_least_fraction_loaded_with_a_runnable_plan() {
        let mut j = job();
        j.steps = Some(vec!["unit".into()]);
        let mut linux = builder("a", 1, None);
        linux.platform = Platform::Linux;
        linux
            .change_slots
            .push(ChangeSlot::of(&j.repo, 11, &j.head));
        let mut mac = builder("b", 2, None);
        mac.slots = 12;
        let mut windows = builder("c", 0, None);
        windows.platform = Platform::Windows;
        windows.state = "draining".into();
        let mut lanes = [linux, mac, windows];
        let slot = lanes[0].change_slots[0].clone();
        let pick = |lanes: &[BuilderRecord], j: &BuildJob| {
            least_loaded(lanes, &recipe(), j, Some(&slot)).map(|b| b.platform)
        };
        assert_eq!(pick(&lanes, &j), Some(Platform::Macos));
        lanes[1].busy = 3;
        assert_eq!(pick(&lanes, &j), Some(Platform::Linux));
        j.steps = Some(vec!["compiler".into()]);
        lanes[1].sdks = Some(keys(&[]));
        assert_eq!(pick(&lanes, &j), None);
        lanes[1].sdks = Some(keys(&["hgraph-sdks"]));
        assert_eq!(pick(&lanes, &j), Some(Platform::Macos));
        lanes[1].missing_toolchains.insert("cmake".into());
        assert_eq!(pick(&lanes, &j), None);
        lanes[1].missing_toolchains.clear();
        lanes[1].takeover_pending = true;
        j.steps = Some(vec!["unit".into()]);
        assert_eq!(pick(&lanes, &j), Some(Platform::Linux));
        j.steps = Some(vec!["linux-only".into()]);
        lanes[0].sdks = Some(keys(&["linux-sdk"]));
        assert_eq!(pick(&lanes, &j), Some(Platform::Linux));
        j.steps = Some(vec!["missing".into()]);
        assert_eq!(pick(&lanes, &j), None);
    }

    #[test]
    fn iteration_prefers_a_ready_lane_before_optional_sdk_coverage() {
        let mut j = job();
        j.issue = 7;
        let mut lanes = [
            builder("all", 4, Some(&["runtime", "hgraph-sdks"])),
            builder("hard", 1, Some(&["runtime"])),
            builder("unknown", 0, None),
        ];
        let pick = |lanes: &[BuilderRecord]| {
            least_loaded(lanes, &recipe(), &j, None).map(|b| b.label.clone())
        };
        assert_eq!(pick(&lanes).as_deref(), Some("hard"));
        lanes[0].state = "draining".into();
        assert_eq!(pick(&lanes).as_deref(), Some("hard"));
        lanes[1].sdks = Some(keys(&["hgraph-sdks"]));
        assert_eq!(pick(&lanes).as_deref(), Some("unknown"));
        lanes[0].state = "active".into();
        assert_eq!(pick(&lanes).as_deref(), Some("unknown"));
        assert_eq!(pick(&lanes[1..2]), None);
        lanes[0].busy = 2;
        assert_eq!(pick(&lanes).as_deref(), Some("all"));
    }

    fn not_run(host: &str, reason: &str) -> Summary {
        let mut s = queued(&job(), &builder(host, 0, None));
        s.status = BuildStatus::NotRun;
        let mut st = StepSummary::new("compiler", StepStatus::NotRun);
        st.reason = Some(reason.into());
        s.steps.push(st);
        s
    }

    /// hgl-ai#1690 hgl-ai#2146: a builder job names its host prefix, a local run says to
    /// use a builder, and only the builder-job wording is read as a missing SDK.
    #[test]
    fn a_missing_sdk_reason_names_its_key() {
        let r = missing_sdk_reason("hgraph-sdks");
        assert_eq!(
            r,
            "needs sdk:hgraph-sdks: set its prefix in [builder.sdk] of this host"
        );
        assert_eq!(missing_sdk(&r), Some("hgraph-sdks"));
        let local = missing_sdk_local_reason("hgraph-sdks");
        assert_eq!(
            local,
            "needs sdk:hgraph-sdks: send the build to a builder (`--platform PLATFORM` or `hgl-ai build gate`)"
        );
        assert_eq!(missing_sdk(&local), None);
        assert_eq!(missing_sdk("needs tool:cmake: not on PATH"), None);
        assert_eq!(missing_sdk("needs sdk:x: something else"), None);
        assert_eq!(missing_sdk("compiler did not run"), None);
    }

    /// hgl-ai#1690 r25: the keys follow the plan the builder makes. A `main` build needs
    /// every step's; a pull request skips main/release-only steps, and the path-filtered
    /// steps of a gate or iteration build (and the steps they need) are soft: a docs-only
    /// change may skip them, which the sender cannot tell.
    #[test]
    fn sdk_needs_follow_the_builders_plan() {
        let r = recipe();
        let mut j = job();
        // `main` (no pull request, no base): every macOS step runs.
        assert_eq!(
            sdk_needs(&r, Platform::Macos, &j),
            needs(&["hgraph-sdks", "runtime", "signing"], &[])
        );
        // A pull request build that is no gate filters by path too (hgl-ai#1698):
        // `compiler` is soft; naming the steps makes them all run.
        j.issue = 7;
        assert_eq!(
            sdk_needs(&r, Platform::Macos, &j),
            needs(&["runtime"], &["hgraph-sdks"])
        );
        let mut named = j.clone();
        named.steps = Some(vec!["compiler".into()]);
        assert_eq!(
            sdk_needs(&r, Platform::Macos, &named),
            needs(&["hgraph-sdks"], &[])
        );
        // A gate build filters by path: `compiler` is soft; `runtime` stays hard because
        // `smoke`, which always runs, needs it.
        j.verdict = Some("macos".into());
        j.base = Some("2".repeat(40));
        assert_eq!(
            sdk_needs(&r, Platform::Macos, &j),
            needs(&["runtime"], &["hgraph-sdks"])
        );
        // A full verdict runs every PR step.
        j.full = true;
        assert_eq!(
            sdk_needs(&r, Platform::Macos, &j),
            needs(&["hgraph-sdks", "runtime"], &[])
        );
        assert_eq!(
            sdk_needs(&r, Platform::Linux, &j),
            needs(&["linux-sdk", "runtime"], &[])
        );
        // Named steps: only theirs.
        j.steps = Some(vec!["unit".into()]);
        assert_eq!(sdk_needs(&r, Platform::Macos, &j), SdkNeeds::default());
        // A selection the recipe refuses needs nothing; the builder refuses it.
        j.steps = Some(vec!["linux-only".into()]);
        assert_eq!(sdk_needs(&r, Platform::Macos, &j), SdkNeeds::default());
    }

    /// hgl-ai#2441: a recipe that declares a release gate places a pull request for the
    /// SDK its nightly steps may need as well.
    #[test]
    fn a_release_declaration_makes_only_what_both_plans_need_hard_for_a_pull_request() {
        let text = |release: &str| {
            format!(
                "repo = \"demo\"\n{release}\
                 [[step]]\nname = \"quick\"\non = [\"pull-request\"]\nrun = \"true\"\nneeds = [\"sdk:pr-sdk\"]\n\
                 [[step]]\nname = \"both\"\nrun = \"true\"\nneeds = [\"sdk:common\"]\n\
                 [[step]]\nname = \"full\"\non = [\"nightly\"]\nrun = \"true\"\nneeds = [\"sdk:nightly-sdk\"]\n"
            )
        };
        let mut j = job();
        j.issue = 7;
        j.base = Some("2".repeat(40));
        j.verdict = Some("linux".into());
        let keys = |l: &[&str]| -> BTreeSet<String> { l.iter().map(|k| k.to_string()).collect() };
        let plain = Recipe::parse(&text("")).unwrap();
        let needs = sdk_needs(&plain, Platform::Linux, &j);
        assert_eq!(needs.hard, keys(&["common", "pr-sdk"]));
        assert!(needs.soft.is_empty());
        // The cut runs the nightly instead: the PR-only SDK is no hard need, the nightly's
        // is a soft one, and a lane with what both need can serve.
        let release =
            Recipe::parse(&text("[release]\npaths = [\"docs\"]\nsteps = [\"full\"]\n")).unwrap();
        let needs = sdk_needs(&release, Platform::Linux, &j);
        assert_eq!(needs.hard, keys(&["common"]));
        assert_eq!(needs.soft, keys(&["nightly-sdk", "pr-sdk"]));
    }

    /// A dependency of an always-running step is hard when its own filter is the only
    /// reason it might not run.
    #[test]
    fn a_step_a_running_step_needs_is_required() {
        let r = Recipe::parse(
            r#"
repo = "demo"
[[step]]
name = "runtime"
run = "true"
paths = ["runtime/**"]
needs = ["sdk:runtime"]
[[step]]
name = "smoke"
run = "true"
paths = ["smoke/**"]
needs = ["step:runtime"]
[[step]]
name = "always"
run = "true"
needs = ["step:smoke"]
"#,
        )
        .unwrap();
        let mut j = job();
        j.verdict = Some("macos".into());
        j.issue = 7;
        assert_eq!(sdk_needs(&r, Platform::Macos, &j), needs(&["runtime"], &[]));
    }

    /// mac256 (no hgraph-sdks) is idle and mac192 (has it) is busy: the job goes to
    /// mac192. A builder that reports no keys is taken only when none advertises them.
    #[test]
    fn placement_prefers_a_builder_that_advertises_the_keys() {
        let n = needs(&["hgraph-sdks"], &[]);
        let mac256 = builder("mac256", 0, Some(&["other"]));
        let mac192 = builder("mac192", 3, Some(&["hgraph-sdks"]));
        let legacy = builder("legacy", 0, None);
        let all = [mac256.clone(), mac192.clone(), legacy.clone()];
        let pick = |bs: &[BuilderRecord], n: &SdkNeeds| {
            choose_serving(bs, Platform::Macos, None, None, n).map(|b| b.map(|b| b.label))
        };
        assert_eq!(pick(&all, &n), Ok(Some("mac192".into())));
        assert_eq!(
            pick(&[mac256.clone(), legacy.clone()], &n),
            Ok(Some("legacy".into()))
        );
        // Without a requirement, the least busy wins as before.
        assert_eq!(pick(&all, &SdkNeeds::default()), Ok(Some("legacy".into())));
        assert_eq!(pick(&[], &n), Ok(None));
    }

    /// hgl-ai#1928: the full holder of the change's slot loses to a peer that can start
    /// now; with every builder full the job queues on the holder; a free peer without a
    /// needed SDK is no peer.
    #[test]
    fn a_builder_that_can_start_now_comes_before_the_warm_slot() {
        let slot = ChangeSlot {
            repo: "demo".into(),
            change: "pr/7".into(),
        };
        let n = needs(&["a"], &[]);
        let mut holder = builder("holder", 4, Some(&["a"]));
        holder.change_slots.push(slot.clone());
        let peer = builder("peer", 1, Some(&["a"]));
        let lacking = builder("lacking", 0, Some(&[]));
        let pick = |bs: &[BuilderRecord]| {
            let b = choose_serving(bs, Platform::Macos, None, Some(&slot), &n)
                .unwrap()
                .unwrap();
            let why = why(bs, &b, None, Some(&slot));
            (b.label, why)
        };
        assert_eq!(
            pick(&[holder.clone(), peer.clone()]),
            (
                "peer".into(),
                "free capacity, load 1/4; slot holder holder cannot start now".into()
            )
        );
        let mut full = peer;
        full.busy = 4;
        let queued = (
            "holder".into(),
            "queue fallback, no eligible builder can start now, load 4/4; \
             holds the change's build slot"
                .into(),
        );
        assert_eq!(pick(&[holder.clone(), full]), queued);
        assert_eq!(pick(&[holder.clone(), lacking]), queued);
        assert_eq!(
            why(&[], &holder, Some("holder"), None),
            "explicit choice, load 4/4"
        );
    }

    /// hgl-ai#1928: a builder lacking only a soft key that can start now comes before a
    /// full one with every key.
    #[test]
    fn a_soft_key_does_not_queue_behind_a_full_builder() {
        let soft = needs(&[], &["hgraph-sdks"]);
        let free = builder("mac256", 0, Some(&[]));
        let full = builder("mac192", 4, Some(&["hgraph-sdks"]));
        let chosen = choose_serving(&[full, free], Platform::Macos, None, None, &soft);
        assert_eq!(chosen.unwrap().unwrap().label, "mac256");
    }

    #[test]
    fn a_drain_queues_only_when_no_active_lane_can_serve_the_request() {
        let mut lane = builder("waiting", 0, Some(&["a", "b"]));
        lane.state = "draining".into();
        let active = builder("busy", 4, Some(&["a"]));
        let pick = |bs: &[BuilderRecord], n: &SdkNeeds| {
            choose_serving(bs, Platform::Macos, None, None, n).map(|b| b.map(|b| b.label))
        };
        let both = [lane.clone(), active];
        assert_eq!(pick(&both, &needs(&["a"], &["b"])), Ok(Some("busy".into())));
        assert_eq!(pick(&both, &needs(&["b"], &[])), Ok(Some("waiting".into())));
        assert_eq!(
            why(&both, &both[0], None, None),
            "queue fallback, no active builder can serve it and this one is draining, load 0/4"
        );
        assert!(pick(&both, &needs(&["c"], &[])).is_err());
        let plain = SdkNeeds::default();
        assert_eq!(pick(&both, &plain), Ok(Some("busy".into())));
        assert_eq!(pick(&both[..1], &plain), Ok(Some("waiting".into())));
        lane.image_digest = Some("comparison".into());
        assert_eq!(pick(&[lane.clone()], &plain), Ok(None));
        lane.image_digest = None;
        lane.state = "retired".into();
        assert_eq!(pick(&[lane], &plain), Ok(None));
    }

    /// hgl-ai#1690 r25: soft keys never refuse a job; a builder that has them is preferred.
    #[test]
    fn soft_keys_prefer_but_never_refuse() {
        let soft = needs(&[], &["hgraph-sdks"]);
        let mac256 = builder("mac256", 0, Some(&[]));
        let mac192 = builder("mac192", 3, Some(&["hgraph-sdks"]));
        let pick = |bs: &[BuilderRecord]| {
            choose_serving(bs, Platform::Macos, None, None, &soft).map(|b| b.map(|b| b.label))
        };
        assert_eq!(pick(&[mac256.clone(), mac192]), Ok(Some("mac192".into())));
        assert_eq!(pick(&[mac256]), Ok(Some("mac256".into())));
    }

    /// hgl-ai#1690: with no builder advertising a hard key, the job is refused at submit
    /// time, naming the key and each builder that lacks it.
    #[test]
    fn a_missing_key_is_refused_at_submit() {
        let n = needs(&["hgraph-sdks"], &["runtime"]);
        let mac256 = builder("mac256", 0, Some(&[]));
        let mac192 = builder("mac192", 0, Some(&["hgraph-sdks"]));
        let why = choose_serving(
            std::slice::from_ref(&mac256),
            Platform::Macos,
            None,
            None,
            &n,
        )
        .unwrap_err();
        assert_eq!(
            why,
            "no macos builder advertises sdk:hgraph-sdks in [builder.sdk] (mac256 lacks sdk:hgraph-sdks)"
        );
        // A named builder that lacks it is refused even when another has it.
        let why = choose_serving(&[mac256, mac192], Platform::Macos, Some("mac256"), None, &n)
            .unwrap_err();
        assert!(
            why.starts_with("no macos builder mac256 advertises"),
            "{why}"
        );
    }

    /// A missing-SDK result is retried on another builder that advertises the key; not
    /// on the one that failed, nor on one that does not report its keys, and not for
    /// another not-run reason.
    #[test]
    fn a_missing_sdk_result_is_rerouted_to_a_compatible_builder() {
        let stale = builder("mac256", 0, Some(&["hgraph-sdks"]));
        let mac192 = builder("mac192", 2, Some(&["hgraph-sdks"]));
        let legacy = builder("legacy", 0, None);
        let done = not_run("mac256", &missing_sdk_reason("hgraph-sdks"));
        let all = [stale.clone(), mac192.clone(), legacy.clone()];
        let none = SdkNeeds::default();
        assert_eq!(
            reroute(&all, &recipe(), &done, Platform::Macos, None, &none).map(|b| b.label),
            Some("mac192".into())
        );
        assert!(
            reroute(
                &[stale.clone(), legacy],
                &recipe(),
                &done,
                Platform::Macos,
                None,
                &none
            )
            .is_none()
        );
        let other = not_run("mac256", "needs tool:cmake: not on PATH");
        assert!(reroute(&all, &recipe(), &other, Platform::Macos, None, &none).is_none());
        let mut passed = done.clone();
        passed.status = BuildStatus::Pass;
        assert!(reroute(&all, &recipe(), &passed, Platform::Macos, None, &none).is_none());
    }

    /// hgl-ai#1690 r22: path-gated steps need A, B and C; the build selected A and B and
    /// lacked B. The retry needs A and B: not the faster spare with B and C, but the
    /// builder with A and B.
    #[test]
    fn the_retry_needs_every_key_the_build_selected() {
        use hgl_ai_proto::build::StepSelection;
        let r = Recipe::parse(
            r#"
repo = "demo"
[[step]]
name = "a"
run = "true"
paths = ["a/**"]
needs = ["sdk:a"]
[[step]]
name = "b"
run = "true"
paths = ["b/**"]
needs = ["sdk:b"]
[[step]]
name = "c"
run = "true"
paths = ["c/**"]
needs = ["sdk:c"]
"#,
        )
        .unwrap();
        let mut done = not_run("warm", &missing_sdk_reason("b"));
        done.steps.clear();
        let mut a = StepSummary::new("a", StepStatus::Pass);
        a.selection = Some(StepSelection::Matched);
        let mut b = StepSummary::new("b", StepStatus::NotRun);
        b.selection = Some(StepSelection::Matched);
        b.reason = Some(missing_sdk_reason("b"));
        let mut c = StepSummary::new("c", StepStatus::Skipped);
        c.selection = Some(StepSelection::Unrelated);
        done.steps = vec![a, b, c];
        assert_eq!(summary_sdk_needs(&r, &done), keys(&["a", "b"]));
        let soft = needs(&[], &["a", "b", "c"]);
        let builders = [
            builder("warm", 0, Some(&["a", "c"])),
            builder("spare", 0, Some(&["b", "c"])),
            builder("third", 3, Some(&["a", "b"])),
        ];
        assert_eq!(
            reroute(&builders, &r, &done, Platform::Macos, None, &soft).map(|b| b.label),
            Some("third".into())
        );
        assert_eq!(
            retry_needs(&soft, &summary_sdk_needs(&r, &done)),
            needs(&["a", "b"], &["c"])
        );
    }

    /// r22: an earlier step's missing tool does not hide a later step's missing SDK.
    #[test]
    fn every_not_run_step_is_read_for_a_missing_sdk() {
        let mut done = not_run("warm", "needs tool:cmake: not on PATH");
        let mut later = StepSummary::new("later", StepStatus::NotRun);
        later.reason = Some(missing_sdk_reason("hgraph-sdks"));
        done.steps.push(later);
        assert_eq!(
            done.not_run_reason().as_deref(),
            Some("needs tool:cmake: not on PATH")
        );
        assert_eq!(summary_missing_sdks(&done), keys(&["hgraph-sdks"]));
    }

    /// Builders advertise key names only; older records without them still parse.
    #[test]
    fn builder_records_carry_sdk_key_names() {
        let b = builder("mac192", 0, Some(&["hgraph-sdks"]));
        let json = serde_json::to_value(&b).unwrap();
        assert_eq!(json["sdks"], serde_json::json!(["hgraph-sdks"]));
        let legacy = builder("legacy", 0, None);
        let json = serde_json::to_value(&legacy).unwrap();
        assert!(json.get("sdks").is_none());
        let back: BuilderRecord = serde_json::from_value(json).unwrap();
        assert_eq!(back.sdks, None);
    }
}
