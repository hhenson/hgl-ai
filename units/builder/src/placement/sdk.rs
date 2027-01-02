//! v2 placement and SDK retry decisions, before any delivery to a host.
use super::*;
use crate::{
    build::{BuildStatus, Summary, Trigger},
    recipe::{Need, Recipe, RecipeError, Step},
    request::{missing_hgraph_tag, missing_sdk},
};

/// The part of a parsed request that can change where work can run.
#[derive(Default, Clone)]
pub struct Plan {
    pub trigger: Trigger,
    pub purpose: crate::client::selection::Purpose,
    pub steps: Option<Vec<String>>,
    pub measurement: bool,
    pub arch: Option<String>,
    pub without: Option<String>,
    /// SDK-free checks the lane generates for this request, separate from
    /// any recipe declarations that happen to use the same names.
    pub generated_checks: Vec<String>,
    /// Only one recipe was available to check omission approvals.
    pub pending_omissions: bool,
    /// An implicit iteration without a base: the lane skips its strict
    /// base markers, so their needs are no requirement (hgl-ai#2913).
    pub unbased: bool,
    /// The checkout may add steps that the trigger leaves out (hgl-ai#7846): none of them
    /// is known, so a plan without a step is no reason to refuse a builder.
    pub provisional: bool,
}

impl Plan {
    /// The lane skips this step for want of a base (hgl-ai#2913): neither
    /// its SDKs nor its tools decide placement, and it runs nothing.
    pub(crate) fn skips(&self, step: &Step) -> bool {
        self.unbased && step.skip_without_base()
    }

    pub(crate) fn declared_steps<'a>(
        &self,
        recipe: &'a Recipe,
        platform: Platform,
        arch: Option<&str>,
    ) -> Result<Vec<&'a Step>, RecipeError> {
        let Some(only) = &self.steps else {
            return recipe.plan(platform, None);
        };
        if !only.iter().any(|name| self.generated_checks.contains(name)) {
            return recipe.plan(platform, Some(only));
        }
        // A generated name is valid without a declaration. Where a declared
        // step does apply, keep its CPU and SDK requirements in the plan.
        let names: Vec<_> = only
            .iter()
            .filter(|name| {
                !self.generated_checks.contains(name)
                    || recipe.steps.iter().any(|step| {
                        step.name == name.as_str() && step.applies(platform) && step.on_arch(arch)
                    })
            })
            .cloned()
            .collect();
        recipe.plan(platform, Some(&names))
    }
}

pub fn serves_hgraph_tag(b: &BuilderRecord, tag: &str) -> bool {
    b.provisions.contains("hgraph-sdks")
        || b.hgraph_sdk_tags
            .as_ref()
            .is_some_and(|tags| tags.contains(tag))
}
/// SDK keys missing during build preparation or in a not-run step.
pub fn summary_missing_sdks(s: &Summary) -> BTreeSet<String> {
    if s.status != BuildStatus::NotRun {
        return BTreeSet::new();
    }
    s.steps
        .iter()
        .filter(|st| st.status == crate::build::StepStatus::NotRun)
        .filter_map(|st| st.reason.as_deref())
        .chain(s.reason.as_deref())
        .filter_map(missing_sdk)
        .map(str::to_owned)
        .collect()
}
/// The [`SdkNeeds`] of `job` on `platform` under `recipe`. A step selection the recipe
/// refuses needs nothing: the builder refuses the job itself.
pub fn sdk_needs(recipe: &Recipe, platform: Platform, job: &Plan) -> SdkNeeds {
    use crate::build::StepSelection;
    let Ok(steps) = job.declared_steps(recipe, platform, job.arch.as_deref()) else {
        return SdkNeeds::default();
    };
    let here = |steps: Vec<_>| -> Vec<&Step> {
        let steps = steps.into_iter();
        steps
            .filter(|s: &&Step| s.on_arch(job.arch.as_deref()))
            .collect()
    };
    let steps = here(steps);
    let trigger = job.trigger.clone();
    let keys_of =
        |steps: &[&Step], trigger: &crate::client::selection::Trigger, paths: StepSelection| {
            // The upper bound includes steps whose omission still needs
            // confirmation. Prefer their SDKs without requiring them.
            let include_pending = job.pending_omissions && paths == StepSelection::Matched;
            // Match driver::drive. Dependencies have already selected
            // their prerequisites when an omission takes effect.
            crate::client::selection::plan_for(steps.to_vec(), trigger, job.purpose, |_| paths)
                .into_iter()
                .filter(|(s, plan)| {
                    !plan.is_skipped()
                        && !job.skips(s)
                        && job.without.as_ref() != Some(&s.name)
                        && (include_pending
                            || !crate::lane::omitted(
                                &recipe.left_out,
                                s,
                                platform,
                                job.arch.as_deref(),
                            ))
                })
                .flat_map(|(step, _)| step.needs())
                .filter_map(|need| match need {
                    Need::Sdk(name) => Some(name),
                    _ => None,
                })
                .collect::<BTreeSet<String>>()
        };
    let keys = |trigger: &crate::client::selection::Trigger, paths| keys_of(&steps, trigger, paths);
    let mut hard = keys(&trigger, StepSelection::Unrelated);
    let mut maybe = keys(&trigger, StepSelection::Matched);
    // Only a PR with a comparison base can switch to the nightly on a
    // release path change (hgl-ai#2441). See selection::plan_release.
    if recipe.release.is_some()
        && matches!(
            trigger,
            crate::client::selection::Trigger::PullRequest { base: Some(_), .. }
        )
    {
        let nightly = crate::client::selection::Trigger::Nightly;
        maybe.extend(keys(&nightly, StepSelection::Matched));
        let both = keys(&nightly, StepSelection::Unrelated);
        maybe.extend(hard.iter().cloned());
        hard.retain(|k| both.contains(k));
    }
    if job.provisional {
        // The steps to add are not among those of the request.
        let main = crate::client::selection::Trigger::Full;
        let all = here(recipe.plan(platform, None).unwrap_or_default());
        maybe.extend(keys_of(&all, &main, StepSelection::Matched));
    }
    let soft = maybe.difference(&hard).cloned().collect();
    SdkNeeds { hard, soft }
}
/// Automatic placement needs a nonempty plan. Include every potentially
/// matched path, but not steps excluded by the trigger.
pub(crate) fn runnable(recipe: &Recipe, job: &Plan, b: &BuilderRecord) -> bool {
    use crate::build::StepSelection;
    if job.arch.is_some() && job.arch != b.arch {
        return false;
    }
    if job.measurement && !b.measurement_jobs {
        return false;
    }
    let Ok(steps) = job.declared_steps(recipe, b.platform, b.arch.as_deref()) else {
        return false;
    };
    let trigger = job.trigger.clone();
    if job.steps.is_some() && steps.iter().any(|s| !s.on_arch(b.arch.as_deref())) {
        return false;
    }
    // The lane requires an applicable unit step before adding checks or other steps.
    let mut any = !job.generated_checks.is_empty() || job.provisional;
    if any
        && !recipe
            .steps
            .iter()
            .any(|s| s.applies(b.platform) && s.on_arch(b.arch.as_deref()))
    {
        return false;
    }
    // A fixed main always packs the pinned test inputs, even for a scripts-only pair.
    any |= job.purpose == crate::client::selection::Purpose::Main;
    let steps = steps
        .into_iter()
        .filter(|s| s.on_arch(b.arch.as_deref()))
        .collect();
    let plan = crate::client::selection::plan_for(steps, &trigger, job.purpose, |_| {
        StepSelection::Matched
    });
    for (step, selected) in plan {
        if selected.is_skipped() || job.skips(step) {
            continue;
        }
        any = true;
        if job.without.as_ref() == Some(&step.name)
            || crate::lane::omitted(&recipe.left_out, step, b.platform, b.arch.as_deref())
        {
            continue;
        }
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
pub(crate) enum Coverage {
    All,
    Hard,
    Unknown,
}

/// How much `b` covers of the keys `hard` and of `all`, the [`SdkNeeds::all`] with them;
/// `None` for a builder known to lack a hard key.
pub(super) fn classify(
    b: &BuilderRecord,
    hard: &BTreeSet<String>,
    all: &BTreeSet<String>,
) -> Option<Coverage> {
    if all.is_empty() || serves(b, all) == Some(true) {
        return Some(Coverage::All);
    }
    match serves(b, hard) {
        Some(true) => Some(Coverage::Hard),
        None => Some(Coverage::Unknown),
        Some(false) => None,
    }
}

pub(crate) fn coverage(recipe: &Recipe, job: &Plan, b: &BuilderRecord) -> Option<Coverage> {
    if !runnable(recipe, job, b) {
        return None;
    }
    let mut plan = job.clone();
    plan.arch.clone_from(&b.arch);
    let needs = sdk_needs(recipe, b.platform, &plan);
    classify(b, &needs.hard, &needs.all())
}

/// Only re-offer a queued request to a peer known to cover all its SDKs.
/// In particular a handoff must not undo an SDK retry.
pub fn eligible(recipe: &Recipe, job: &Plan, b: &BuilderRecord) -> bool {
    coverage(recipe, job, b) == Some(Coverage::All)
}

/// Non-gating jobs can choose across platforms. A warm cache only breaks
/// ties at the same fraction of occupied slots.
pub fn least_loaded<'a>(
    builders: &'a [BuilderRecord],
    recipe: &Recipe,
    job: &Plan,
    change: Option<&ChangeSlot>,
) -> Option<&'a BuilderRecord> {
    ranked(builders, Some(recipe), job, change)
}

pub(crate) fn can_serve(recipe: &Recipe, job: &Plan, b: &BuilderRecord) -> bool {
    coverage(recipe, job, b).is_some()
}

pub(crate) fn ranked<'a>(
    builders: &'a [BuilderRecord],
    recipe: Option<&Recipe>,
    job: &Plan,
    change: Option<&ChangeSlot>,
) -> Option<&'a BuilderRecord> {
    let covers =
        |b: &BuilderRecord| recipe.map_or(Some(Coverage::Unknown), |r| coverage(r, job, b));
    ranked_by(builders, covers, change)
}

/// [`ranked`], where the builders do not all run the same plan.
pub(crate) fn ranked_by<'a>(
    builders: &'a [BuilderRecord],
    covers: impl Fn(&BuilderRecord) -> Option<Coverage>,
    change: Option<&ChangeSlot>,
) -> Option<&'a BuilderRecord> {
    builders
        .iter()
        .filter(|b| {
            b.power.awake()
                && b.reachable
                && (b.state == "active" || b.state == "draining" && b.image_digest.is_none())
        })
        .filter_map(|b| covers(b).map(|sdk| (b, sdk)))
        .min_by_key(|(b, sdk)| {
            (
                b.state == "draining",
                !b.ready(),
                b.takeover_pending,
                b.load_key(),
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
    use crate::build::StepSelection;
    let mut keys = summary_missing_sdks(s);
    for st in &s.steps {
        if st.status == crate::build::StepStatus::Skipped
            || st.trigger_skip.is_some()
            || st.selection == Some(StepSelection::Unrelated)
        {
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
