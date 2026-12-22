//! Live builder and running-build telemetry (hgl-ai#23 interim slice).
//!
//! Reads `Bus::builders()` (which overlays `HGL_STATE/mode` and `HGL_STATE/builder.<label>`
//! onto `HGL_HOSTS/builder.*` and `power_entries()`) and `HGL_BUILD/run.*` directly,
//! preserving compatibility with older `Summary` records lacking `issue` or `total_steps`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use hgl_ai_build_client::{Recipe, store::recipe_get};
use hgl_ai_bus::{ActiveRun, Bus, power::PowerObservation};
use hgl_ai_proto::build::{
    BuildJob, BuildStatus, BuilderRecord, Platform, RemoteBoot, RestartWindow, StepStatus, Summary,
};
use hgl_ai_proto::redact::single_line;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::App;
use crate::api::ApiError;
use crate::threads::{reader, unavailable};

type AppState = State<Arc<App>>;
type ApiResult = Result<Json<Value>, ApiError>;

mod titles;

const FETCH_CONCURRENCY: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunningBuildOut {
    pub id: String,
    /// Inbox-only deliveries have no run revision yet.
    pub revision: Option<u64>,
    pub builder_job: bool,
    pub repo: String,
    pub issue: Option<u64>,
    pub pr: Option<u64>,
    pub title: Option<String>,
    pub head: Option<String>,
    pub base: Option<String>,
    pub host: String,
    pub platform: String,
    pub status: String,
    pub started_at: String,
    pub requester: Option<String>,
    pub current_step: Option<String>,
    pub step_index: Option<u32>,
    pub total_steps: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuilderOut {
    pub label: String,
    pub platform: String,
    pub arch: String,
    pub executor: String,
    pub proxy: Option<String>,
    pub state: String,
    pub advertised_state: String,
    pub reachable: bool,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_boot: Option<RemoteBoot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_window: Option<RestartWindow>,
    pub power: String,
    pub power_observation: Option<PowerObservation>,
    pub busy: u32,
    pub slots: u32,
    pub queue_depth: u64,
    pub free_gb: Option<u64>,
    pub toolchains: BTreeMap<String, String>,
    pub updated_at: String,
    pub running: Vec<RunningBuildOut>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BridgePower {
    pub host: String,
    pub power: String,
    pub power_observation: Option<PowerObservation>,
    pub updated_at: String,
}

/// Keep the selected heartbeat at the original wire location. The other
/// bucket can still supersede an older replay of its own advertisement.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PowerChoice<T> {
    #[serde(flatten)]
    current: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    alternate: Option<T>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildersResponse {
    pub builders: Vec<BuilderOut>,
    /// Bridge heartbeats for foreground work, independent of builder and run writes.
    pub bridge_power: BTreeMap<String, PowerChoice<BridgePower>>,
    pub queued: Vec<RunningBuildOut>,
    /// Carry the exact job identity even before the browser's run watch catches up.
    pub stale_runs: Vec<RunningBuildOut>,
}

fn count_recipe_steps(recipe: &Recipe, platform: Platform) -> Option<u32> {
    let n = recipe.steps.iter().filter(|s| s.applies(platform)).count();
    u32::try_from(n).ok()
}

async fn run_recipe<'a>(
    bus: &Bus,
    cache: &'a mut HashMap<(String, Option<u64>), Option<Recipe>>,
    s: &Summary,
) -> Option<&'a Recipe> {
    use std::collections::hash_map::Entry;
    match cache.entry((s.repo.clone(), s.recipe_rev)) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(
            recipe_get(bus, &s.repo, s.recipe_rev)
                .await
                .ok()
                .flatten()
                .map(|stored| stored.recipe),
        ),
    }
    .as_ref()
}

// Every parallel step shares this progress write. Keep the run while any step
// could still be in budget, including when its limit is unknown.
fn stale_step(run: &ActiveRun, recipe: Option<&Recipe>, sleeping: bool, now: i64) -> bool {
    let s = &run.summary;
    if s.status != BuildStatus::Running || sleeping || now <= run.updated_at {
        return false;
    }
    let elapsed = now.abs_diff(run.updated_at);
    let mut active = s
        .steps
        .iter()
        .filter(|st| st.status == StepStatus::Running)
        .peekable();
    active.peek().is_some()
        && active.all(|st| {
            // Only legacy steps need a recipe lookup. Without a pin the active
            // hub recipe is a best estimate, never an override for --recipe FILE.
            st.time_limit_secs
                .or_else(|| {
                    recipe?
                        .steps
                        .iter()
                        .find(|step| step.name == st.name && step.applies(s.platform))
                        .map(|step| step.time_limit().as_secs())
                })
                .is_some_and(|limit| elapsed > limit)
        })
}

#[derive(Default)]
struct PrLookups {
    car_by_job: HashMap<String, u64>,
    car_by_head: HashMap<(String, String, Option<String>), u64>,
    pr_by_head: HashMap<(String, String), u64>,
    open_prs: BTreeSet<(String, u64)>,
    task_pr: HashMap<(String, u64), u64>,
}

fn parse_pr_lookups(prs_text: &str) -> PrLookups {
    let mut out = PrLookups::default();
    for line in prs_text.lines() {
        if let Some(rest) = line.strip_prefix("# taskpr\t") {
            let parts: Vec<&str> = rest.split('\t').collect();
            if parts.len() == 3
                && let (Ok(issue), Ok(pr)) = (parts[1].parse::<u64>(), parts[2].parse::<u64>())
            {
                out.task_pr.insert((parts[0].to_string(), issue), pr);
            }
        } else if let Some(rest) = line.strip_prefix("# car\t") {
            if let Ok(v) = serde_json::from_str::<Value>(rest)
                && let (Some(repo), Some(pr)) = (
                    v.get("repo").and_then(Value::as_str),
                    v.get("pr").and_then(Value::as_u64),
                )
            {
                if let Some(head) = v.get("head").and_then(Value::as_str) {
                    let base = v.get("base").and_then(Value::as_str).map(str::to_string);
                    out.car_by_head
                        .insert((repo.to_string(), head.to_string(), base), pr);
                }
                if let Some(builds) = v.get("builds").and_then(Value::as_array) {
                    for b in builds {
                        if let Some(job) = b.get("job").and_then(Value::as_str) {
                            out.car_by_job.insert(job.to_string(), pr);
                        }
                    }
                }
            }
        } else if !line.starts_with('#') && !line.trim().is_empty() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 7
                && let Ok(num) = parts[1].parse::<u64>()
            {
                out.open_prs.insert((parts[0].to_string(), num));
                out.pr_by_head
                    .insert((parts[0].to_string(), parts[2].to_string()), num);
            }
        }
    }
    out
}

#[derive(Clone)]
struct TreeRef {
    issue: u64,
    review: bool,
}

fn parse_active_seat_trees(tasks_text: &str) -> HashMap<(String, String), TreeRef> {
    let mut out = HashMap::new();
    for line in tasks_text.lines() {
        let Some(rest) = line.strip_prefix("# tree\t") else {
            continue;
        };
        let parts: Vec<&str> = rest.split('\t').collect();
        if parts.len() < 10 {
            continue;
        }
        let Ok(issue) = parts[3].parse::<u64>() else {
            continue;
        };
        let kind = parts[6];
        if matches!(kind, "done" | "landed" | "closed") {
            continue;
        }
        let seat = parts[1];
        let repo = parts[2];
        let review = parts[4] == "review";
        out.insert(
            (seat.to_string(), repo.to_string()),
            TreeRef { issue, review },
        );
    }
    out
}

fn resolve_issue_and_pr(
    s: &RunningBuildOut,
    lookups: &PrLookups,
    trees: &HashMap<(String, String), TreeRef>,
) -> (Option<u64>, Option<u64>) {
    if let Some(&pr) = lookups.car_by_job.get(&s.id) {
        return (s.issue, Some(pr));
    }
    if let Some(head) = &s.head {
        if let Some(&pr) = lookups
            .car_by_head
            .get(&(s.repo.clone(), head.clone(), s.base.clone()))
        {
            return (s.issue, Some(pr));
        }
        if let Some(&pr) = lookups.pr_by_head.get(&(s.repo.clone(), head.clone())) {
            return (s.issue, Some(pr));
        }
    }
    if let Some(n) = s.issue {
        if s.base.is_some() || lookups.open_prs.contains(&(s.repo.clone(), n)) {
            return (Some(n), Some(n));
        }
        return (Some(n), lookups.task_pr.get(&(s.repo.clone(), n)).copied());
    }
    if let Some(req) = &s.requester
        && let Some(tree) = trees.get(&(req.clone(), s.repo.clone()))
    {
        if tree.review {
            return (Some(tree.issue), Some(tree.issue));
        }
        let pr = lookups.task_pr.get(&(s.repo.clone(), tree.issue)).copied();
        return (Some(tree.issue), pr);
    }
    (None, None)
}

fn running_step_info(s: &Summary) -> (Option<String>, Option<u32>) {
    let mut running = s
        .steps
        .iter()
        .enumerate()
        .filter(|(_, st)| st.status == StepStatus::Running);
    let Some((position, first)) = running.next() else {
        return (None, u32::try_from(s.steps.len()).ok());
    };
    let others = running.count();
    let name = single_line(&first.name, 80);
    let name = if others == 0 {
        name
    } else {
        format!("{name} +{others}")
    };
    (
        Some(name),
        first.index.or_else(|| u32::try_from(position + 1).ok()),
    )
}

fn project_run(
    s: &Summary,
    lookups: &PrLookups,
    trees: &HashMap<(String, String), TreeRef>,
    total_steps: Option<u32>,
    builder_sleeping: bool,
) -> RunningBuildOut {
    let (current_step, step_index) = running_step_info(s);
    let status = if builder_sleeping && s.status == BuildStatus::Running {
        "paused"
    } else {
        s.status.as_str()
    };
    let mut out = RunningBuildOut {
        id: single_line(&s.id, 80),
        revision: None,
        builder_job: s.builder_job,
        repo: single_line(&s.repo, 120),
        issue: s.issue.filter(|&n| n > 0),
        pr: None,
        title: None,
        head: s.head.as_deref().map(|h| single_line(h, 64)),
        base: s.base.as_deref().map(|b| single_line(b, 120)),
        host: single_line(&s.host, 80),
        platform: s.platform.as_str().to_string(),
        status: status.to_string(),
        started_at: single_line(&s.started_at, 40),
        requester: s.requester.as_deref().map(|r| single_line(r, 80)),
        current_step,
        step_index,
        total_steps,
    };
    (out.issue, out.pr) = resolve_issue_and_pr(&out, lookups, trees);
    out
}

fn project_pending(
    job: &BuildJob,
    builder: &BuilderRecord,
    enqueued: &str,
    lookups: &PrLookups,
    trees: &HashMap<(String, String), TreeRef>,
) -> RunningBuildOut {
    let mut out = RunningBuildOut {
        id: single_line(&job.id, 80),
        revision: None,
        builder_job: true,
        repo: single_line(&job.repo, 120),
        issue: (job.issue > 0).then_some(job.issue),
        pr: None,
        title: None,
        head: Some(single_line(&job.head, 64)),
        base: job.base.as_deref().map(|b| single_line(b, 120)),
        host: single_line(&builder.label, 80),
        platform: builder.platform.as_str().to_string(),
        status: BuildStatus::Queued.as_str().to_string(),
        started_at: single_line(enqueued, 40),
        requester: Some(single_line(&job.requester, 80)),
        current_step: None,
        step_index: None,
        total_steps: None,
    };
    (out.issue, out.pr) = resolve_issue_and_pr(&out, lookups, trees);
    out
}

fn power_label(p: &hgl_ai_proto::Power) -> &'static str {
    match p {
        hgl_ai_proto::Power::Awake => "awake",
        hgl_ai_proto::Power::Sleeping { .. } => "sleeping",
        hgl_ai_proto::Power::PresumedAsleep { .. } => "presumed-asleep",
    }
}

type Observed<T> = (T, Option<PowerObservation>);

/// Resolve each source by revision before comparing heartbeat stamps across
/// buckets. A reservation wins a tied stamp, as in the initial watch.
fn current_power<T>(
    rows: impl IntoIterator<Item = Observed<T>>,
    key: impl Fn(&T) -> String,
    updated: impl Fn(&T) -> &str,
) -> BTreeMap<String, PowerChoice<Observed<T>>> {
    let mut choices = BTreeMap::new();
    let mut reservations = BTreeMap::new();
    let single = |current| PowerChoice {
        current,
        alternate: None,
    };
    for (record, observation) in rows {
        let id = key(&record);
        if let Some(PowerObservation::Power {
            revision,
            effective_at,
        }) = observation
        {
            let rank = (revision, effective_at);
            if reservations.get(&id).is_none_or(|(prior, _)| rank > *prior) {
                reservations.insert(id, (rank, (record, observation)));
            }
        } else {
            // HGL_HOSTS has one key per advertisement.
            choices.insert(id, single((record, observation)));
        }
    }
    for (id, (_, mut row)) in reservations {
        if let Some(choice) = choices.get_mut(&id) {
            if updated(&row.0) >= updated(&choice.current.0) {
                std::mem::swap(&mut choice.current, &mut row);
            }
            choice.alternate = Some(row);
        } else {
            choices.insert(id, single(row));
        }
    }
    choices
}

async fn snapshot(bus: &Bus, app: &App) -> Result<BuildersResponse, hgl_ai_bus::BusError> {
    snapshot_at(bus, app, chrono::Utc::now().timestamp()).await
}

async fn snapshot_at(
    bus: &Bus,
    app: &App,
    now: i64,
) -> Result<BuildersResponse, hgl_ai_bus::BusError> {
    let builders = bus.observed_builders(now).await?;
    let lanes = current_power(
        builders.iter().map(|(b, obs)| (b, Some(*obs))),
        |b| b.label.clone(),
        |b| &b.updated_at,
    );
    let inboxes: Vec<_> = lanes.values().map(|lane| lane.current.0).collect();
    let activity = bus.build_activity(inboxes).await?;

    let prs_text = bus
        .state_get("prs")
        .await
        .ok()
        .flatten()
        .map(|e| e.value)
        .unwrap_or_default();
    let tasks_text = bus
        .state_get("tasks")
        .await
        .ok()
        .flatten()
        .map(|e| e.value)
        .unwrap_or_default();
    let lookups = parse_pr_lookups(&prs_text);
    let trees = parse_active_seat_trees(&tasks_text);

    // A foreground command runs on the bridge host, which may have no builder.
    let foreground_hosts: BTreeSet<_> = activity
        .runs
        .iter()
        .filter(|r| !r.summary.builder_job)
        .map(|r| &r.summary.host)
        .collect();
    let mut sleeping_hosts = BTreeSet::new();
    let mut bridge_power = BTreeMap::new();
    if !foreground_hosts.is_empty() {
        let hosts = current_power(
            bus.observed_hosts(now).await?,
            |h| h.key(),
            |h| &h.updated_at,
        );
        let project = |(host, power_observation): Observed<hgl_ai_proto::HostRecord>| BridgePower {
            host: single_line(&host.host, 80),
            power: power_label(&host.power).into(),
            power_observation,
            updated_at: single_line(&host.updated_at, 40),
        };
        for (key, PowerChoice { current, alternate }) in hosts {
            let host = &current.0;
            if !foreground_hosts.contains(&host.host) {
                continue;
            }
            if !host.power.awake() {
                sleeping_hosts.insert(host.host.clone());
            }
            bridge_power.insert(
                single_line(&key, 160),
                PowerChoice {
                    current: project(current),
                    alternate: alternate.map(project),
                },
            );
        }
    }

    let mut recipe_cache = HashMap::new();
    let mut running_by_builder: HashMap<String, Vec<RunningBuildOut>> = HashMap::new();
    let mut queued = Vec::new();
    let mut queued_counts: HashMap<String, u64> = HashMap::new();
    let mut stale_runs = Vec::new();
    for run in &activity.runs {
        let s = &run.summary;
        let sleeping = lanes
            .get(&s.host)
            .is_some_and(|lane| !lane.current.0.power.awake())
            || (!s.builder_job && sleeping_hosts.contains(&s.host));
        let needs_limit = s
            .steps
            .iter()
            .any(|st| st.status == StepStatus::Running && st.time_limit_secs.is_none());
        let recipe = if s.status != BuildStatus::Queued && (s.total_steps.is_none() || needs_limit)
        {
            run_recipe(bus, &mut recipe_cache, s).await
        } else {
            None
        };
        let total_steps = s
            .total_steps
            .or_else(|| count_recipe_steps(recipe?, s.platform));
        let mut projected = project_run(s, &lookups, &trees, total_steps, sleeping);
        projected.revision = Some(run.revision);
        if stale_step(run, recipe, sleeping, now) {
            projected.status = "stale".into();
            stale_runs.push(projected);
            continue;
        }
        if s.status == BuildStatus::Queued {
            *queued_counts.entry(s.host.clone()).or_insert(0) += 1;
            queued.push(projected);
        } else {
            running_by_builder
                .entry(s.host.clone())
                .or_default()
                .push(projected);
        }
    }

    let mut out_builders = Vec::with_capacity(builders.len());
    for (b, observation) in &builders {
        // Retain all advertisements, but attach each job to the same
        // observation that determined whether the lane was asleep.
        let selected = lanes[&b.label].current.1 == Some(*observation);
        let mut running = Vec::new();
        let mut queue_depth = 0;
        if selected {
            running = running_by_builder.remove(&b.label).unwrap_or_default();
            queue_depth = queued_counts.get(&b.label).copied().unwrap_or(0);
            if let Some(jobs) = activity.pending.get(&b.label) {
                for (job, enqueued) in jobs {
                    queue_depth += 1;
                    queued.push(project_pending(job, b, enqueued, &lookups, &trees));
                }
            }
        }
        running.sort_by(|a, c| {
            a.started_at
                .cmp(&c.started_at)
                .then_with(|| a.id.cmp(&c.id))
        });
        let state = if b.reachable {
            single_line(&b.state, 40)
        } else if b
            .restart_window
            .is_some_and(|w| w.expects_outage(chrono::Utc::now()))
        {
            "expected restart".to_string()
        } else {
            "unreachable".to_string()
        };
        let toolchains = b
            .toolchains
            .iter()
            .map(|(k, v)| (single_line(k, 60), single_line(v, 160)))
            .collect();
        out_builders.push(BuilderOut {
            label: single_line(&b.label, 80),
            platform: b.platform.as_str().to_string(),
            arch: single_line(&b.arch, 40),
            executor: single_line(&b.executor, 40),
            proxy: b.proxy.as_deref().map(|p| single_line(p, 80)),
            state,
            advertised_state: single_line(&b.state, 40),
            reachable: b.reachable,
            reason: b.reason.as_deref().map(|r| single_line(r, 200)),
            remote_boot: b.remote_boot,
            restart_window: b.restart_window,
            power: power_label(&b.power).to_string(),
            power_observation: Some(*observation),
            busy: b.busy,
            slots: b.slots,
            queue_depth,
            free_gb: b.free_gb,
            toolchains,
            updated_at: single_line(&b.updated_at, 40),
            running,
        });
    }

    queued.sort_by(|a, b| {
        a.started_at
            .cmp(&b.started_at)
            .then_with(|| a.id.cmp(&b.id))
    });

    let running = out_builders
        .iter_mut()
        .flat_map(|b| &mut b.running)
        .collect();
    titles::fill(app, running).await;

    Ok(BuildersResponse {
        builders: out_builders,
        bridge_power,
        queued,
        stale_runs,
    })
}

/// `GET /api/telemetry/builders`: live builder records, queue depths and running builds.
pub async fn list(State(app): AppState, h: HeaderMap) -> ApiResult {
    let bus = reader(&app, &h)?;
    match snapshot(bus, &app).await {
        Ok(resp) => Ok(Json(json!(resp))),
        Err(_) => Err(unavailable()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::build::{BUILD_VERSION, StepSummary, Tests};

    #[test]
    fn repeated_reservations_are_ordered_before_comparing_direct_heartbeats() {
        let reservation = |revision, effective_at| {
            Some(PowerObservation::Power {
                revision,
                effective_at,
            })
        };
        let direct = (
            "20261128T000002Z",
            Some(PowerObservation::Hosts { revision: 1 }),
        );
        let older = ("20261128T000003Z", reservation(10, 1));
        let newer = ("20261128T000001Z", reservation(11, 2));
        let presumed = (newer.0, reservation(11, 122));
        let choice = |rows| {
            current_power(rows, |_| "lane".into(), |stamp: &&str| *stamp)
                .remove("lane")
                .unwrap()
        };
        for rows in [[older, newer, direct], [direct, newer, older]] {
            let lane = choice(rows);
            assert_eq!(lane.current, direct);
            assert_eq!(lane.alternate, Some(newer));
        }
        let tied = (newer.0, direct.1);
        let lane = choice([presumed, tied, newer]);
        assert_eq!(lane.current, presumed);
        assert_eq!(lane.alternate, Some(tied));
        assert_eq!(choice([presumed, older, newer]).current, presumed);
    }

    fn base_summary(id: &str) -> Summary {
        Summary {
            reused: None,
            builder_job: true,
            slot: None,
            worktree: false,
            reoffered_from: None,
            queued_ms: None,
            queue_position: None,
            attempt: None,
            previous_attempts: Vec::new(),
            source_head: None,
            checkout_sha: None,
            tree: None,
            v: BUILD_VERSION,
            id: id.into(),
            repo: "hgl-ai".into(),
            head: Some("abcdef1234567890abcdef1234567890abcdef12".into()),
            base: None,
            base_sha: None,
            base_tree: None,
            dirty: false,
            host: "linux192".into(),
            platform: Platform::Linux,
            executor: "local".into(),
            proxy: None,
            requester: Some("w20".into()),
            issue: None,
            status: BuildStatus::Running,
            reason: None,
            not_run_cause: None,
            recipe_rev: Some(12),
            started_at: "20261207T171823Z".into(),
            ended_at: None,
            wall_ms: 0,
            log_dir: String::new(),
            steps: vec![
                StepSummary::new("fmt", StepStatus::Pass),
                StepSummary::new("test", StepStatus::Running),
            ],
            total_steps: None,
            errors: vec![],
            errors_total: 0,
            tests: Tests::default(),
            warnings_total: 0,
            warnings: BTreeMap::new(),
            admission: None,
        }
    }

    #[test]
    fn retry_progress_restarts_only_the_current_attempt_budget() {
        let mut run = ActiveRun {
            summary: base_summary("example"),
            revision: 11,
            updated_at: 10_000,
        };
        run.summary.steps[1].time_limit_secs = Some(60);
        assert!(stale_step(&run, None, false, 10_061));
        run.revision += 1;
        run.updated_at += 50;
        assert!(!stale_step(&run, None, false, 10_061));
        assert!(!stale_step(&run, None, false, 10_110));
        assert!(stale_step(&run, None, false, 10_111));
    }

    #[test]
    fn expiry_uses_last_hub_write_and_all_running_step_limits() {
        let recipe = Recipe::parse(
            r#"
repo = "hgl-ai"
[[step]]
name = "test"
run = "test"
time = "10m"
[[step]]
name = "lint"
run = "lint"
[[step]]
name = "other"
run = { windows = "check" }
time = "1s"
"#,
        )
        .unwrap();
        let mut run = ActiveRun {
            summary: base_summary("example"),
            revision: 11,
            updated_at: 10_000,
        };
        run.summary.total_steps = Some(3);
        assert!(!stale_step(&run, Some(&recipe), false, 9_999));
        assert!(!stale_step(&run, Some(&recipe), false, 10_600));
        assert!(stale_step(&run, Some(&recipe), false, 10_601));
        assert!(!stale_step(&run, Some(&recipe), true, 10_601));
        for status in [
            BuildStatus::Paused,
            BuildStatus::Queued,
            BuildStatus::Stopped,
        ] {
            run.summary.status = status;
            assert!(!stale_step(&run, Some(&recipe), false, 10_601));
        }
        run.summary.status = BuildStatus::Running;
        run.summary
            .steps
            .push(StepSummary::new("lint", StepStatus::Running));
        assert!(!stale_step(&run, Some(&recipe), false, 13_600));
        assert!(stale_step(&run, Some(&recipe), false, 13_601));
        run.summary.steps[2].name = "other".into();
        assert!(!stale_step(&run, Some(&recipe), false, 13_601));
        run.summary.steps.clear();
        assert!(!stale_step(&run, Some(&recipe), false, 13_601));
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn foreground_expiry_respects_file_limits_and_bridge_power_without_a_lane() {
        let hub = hgl_ai_test_hub::TestHub::start();
        let bus = Bus::connect_url(hub.url(), None).await.unwrap();
        bus.provision().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = hgl_ai_config::Config::new("hub");
        cfg.paths.data_dir = dir.path().display().to_string();
        cfg.console = Some(hgl_ai_config::Console {
            url: "https://console.example.com".into(),
            ..Default::default()
        });
        let app = App::new(cfg).unwrap();
        let recipe = b"repo='hgl-ai'\n[[step]]\nname='test'\nrun='check'\ntime='1m'";
        bus.build_put("recipe.hgl-ai", recipe).await.unwrap();
        let mut s = base_summary("20261207-180001-bbbbbb");
        s.host = "lab".into();
        s.builder_job = false;
        s.recipe_rev = None;
        let key = hgl_ai_proto::build::run_key(&s.id);
        bus.build_put(&key, &serde_json::to_vec(&s).unwrap())
            .await
            .unwrap();
        let legacy = bus.build_get(&key).await.unwrap().unwrap();
        let stale = snapshot_at(&bus, &app, legacy.created + 61).await.unwrap();
        assert_eq!(stale.stale_runs[0].revision, Some(legacy.revision));

        s.steps[1].time_limit_secs = Some(3600);
        bus.build_put(&key, &serde_json::to_vec(&s).unwrap())
            .await
            .unwrap();
        let file = bus.build_get(&key).await.unwrap().unwrap();
        let deadline = file.created + 3600;
        let in_budget = snapshot_at(&bus, &app, deadline).await.unwrap();
        assert!(in_budget.stale_runs.is_empty());
        let expired = snapshot_at(&bus, &app, deadline + 1).await.unwrap();
        assert_eq!(expired.stale_runs[0].revision, Some(file.revision));
        assert_eq!(expired.stale_runs[0].head, s.head);
        assert_eq!(expired.stale_runs[0].status, "stale");
        bus.host_put(
            &serde_json::from_value(json!({
                "host": "lab", "seats": [], "memcap_gb": 8, "work_root_free_gb": 100,
                "updated_at": s.started_at,
                "power": {"state": "sleeping", "since": deadline, "grace_until": deadline + 600}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let sleeping = snapshot_at(&bus, &app, deadline + 1).await.unwrap();
        assert!(sleeping.builders.is_empty());
        assert!(sleeping.stale_runs.is_empty());
        let bridge = &sleeping.bridge_power["lab"];
        assert!(bridge.alternate.is_none());
        assert_eq!(bridge.current.power, "sleeping");
        assert!(matches!(
            bridge.current.power_observation,
            Some(PowerObservation::Hosts { revision: 1.. })
        ));
        assert_eq!(bridge.current.updated_at, s.started_at);
        assert_eq!(bus.build_revision(&key).await.unwrap(), file.revision);
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn pinned_review_limit_uses_the_observed_run_revision() {
        let hub = hgl_ai_test_hub::TestHub::start();
        let bus = Bus::connect_url(hub.url(), None).await.unwrap();
        bus.provision().await.unwrap();
        let recipe = b"repo='hgl-ai'\n[[step]]\nname='test'\nrun='check'\ntime='1m'";
        let mut s = base_summary("20261207-180001-aaaaaa");
        s.recipe_rev = Some(bus.build_put("review-recipe.hgl-ai", recipe).await.unwrap());
        s.total_steps = Some(2);
        let key = hgl_ai_proto::build::run_key(&s.id);
        let rev = bus
            .build_put(&key, &serde_json::to_vec(&s).unwrap())
            .await
            .unwrap();
        let run = bus.build_activity(&[]).await.unwrap().runs.pop().unwrap();
        let mut cache = HashMap::new();
        let pinned = run_recipe(&bus, &mut cache, &run.summary).await.unwrap();
        let written = bus.build_get(&key).await.unwrap().unwrap().created;
        assert_eq!(run.revision, rev);
        assert!(!stale_step(&run, Some(pinned), false, written + 60));
        assert!(stale_step(&run, Some(pinned), false, written + 61));
        assert_eq!(bus.build_revision(&key).await.unwrap(), rev);
    }

    #[test]
    fn parallel_progress_uses_the_recipe_position() {
        let mut s = base_summary("example");
        s.steps[1].index = Some(9);
        s.steps.push(StepSummary::new("lint", StepStatus::Running));
        s.steps.push(StepSummary::new("docs", StepStatus::Pass));
        assert_eq!(running_step_info(&s), (Some("test +1".into()), Some(9)));
        s.steps[2].status = StepStatus::Pass;
        assert_eq!(running_step_info(&s), (Some("test".into()), Some(9)));
        s.steps[1].status = StepStatus::Pass;
        assert_eq!(running_step_info(&s), (None, Some(4)));
    }

    #[test]
    fn resolves_pr_and_step_index_for_new_and_legacy_summaries() {
        let prs = "# taskpr\thgl-ai\t23\t1389\n\
                   # car\t{\"repo\":\"hgl-ai\",\"pr\":1390,\"position\":1,\"car\":true,\"head\":\"1111\",\"base\":\"main\",\"state\":\"waiting for build\",\"since\":\"20261207T170000Z\",\"builds\":[{\"platform\":\"linux\",\"state\":\"building\",\"builder\":\"linux192\",\"job\":\"20261207-171823-legacy\"}]}\n";
        let tasks = "# tree\tlinux192\tw20\thgl-ai\t23\timplement\t20261207T170000Z\tassign\tcontroller\tw20\t20261207T170000Z\n";
        let lookups = parse_pr_lookups(prs);
        let trees = parse_active_seat_trees(tasks);

        // New summary carrying `issue` (implementor issue 23 -> PR 1389 via # taskpr) and `total_steps`.
        let mut s_new = base_summary("20261207-171823-a2aad9");
        s_new.issue = Some(23);
        s_new.total_steps = Some(59);
        let out_new = project_run(&s_new, &lookups, &trees, s_new.total_steps, false);
        assert_eq!(out_new.issue, Some(23));
        assert_eq!(out_new.pr, Some(1389));
        assert_eq!(out_new.current_step.as_deref(), Some("test"));
        assert_eq!(out_new.step_index, Some(2));
        assert_eq!(out_new.total_steps, Some(59));

        // Legacy summary without `issue` or `total_steps`, matched by # car job id and recipe step count.
        let mut s_old = base_summary("20261207-171823-legacy");
        s_old.requester = Some("controller".into());
        let recipe_toml = r#"
repo = "hgl-ai"
[[step]]
name = "fmt"
run = "cargo fmt"
[[step]]
name = "test"
platforms = ["linux"]
run = "cargo test"
[[step]]
name = "mac-only"
platforms = ["macos"]
run = "cargo test"
[[step]]
name = "windows-command"
run = { windows = "cargo test" }
"#;
        let count = count_recipe_steps(&Recipe::parse(recipe_toml).unwrap(), Platform::Linux);
        assert_eq!(count, Some(2));
        let out_old = project_run(&s_old, &lookups, &trees, count, false);
        assert_eq!(out_old.pr, Some(1390));
        assert_eq!(out_old.step_index, Some(2));
        assert_eq!(out_old.total_steps, Some(2));

        // Legacy seat summary without `issue` falls back to active seat task tree + # taskpr.
        let s_seat = base_summary("20261207-171823-seat");
        let out_seat = project_run(&s_seat, &lookups, &trees, count, false);
        assert_eq!(out_seat.issue, Some(23));
        assert_eq!(out_seat.pr, Some(1389));
    }

    #[test]
    fn redacts_untrusted_text_in_projected_runs() {
        let mut s = base_summary("20261207-171823-a2aad9");
        s.requester = Some("w20\nfake-header".into());
        let out = project_run(&s, &PrLookups::default(), &HashMap::new(), Some(5), false);
        assert!(!out.requester.as_deref().unwrap().contains('\n'));
    }
}
