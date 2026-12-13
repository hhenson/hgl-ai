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
use futures::stream::{self, StreamExt, TryStreamExt};
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{
    BuildJob, BuildStatus, BuilderRecord, Platform, RemoteBoot, RestartWindow, StepStatus, Summary,
    recipe_key,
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
    pub busy: u32,
    pub slots: u32,
    pub queue_depth: u64,
    pub free_gb: Option<u64>,
    pub toolchains: BTreeMap<String, String>,
    pub updated_at: String,
    pub running: Vec<RunningBuildOut>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildersResponse {
    pub builders: Vec<BuilderOut>,
    pub queued: Vec<RunningBuildOut>,
}

#[derive(Deserialize)]
struct MinRecipe {
    #[serde(default)]
    step: Vec<MinStep>,
}

#[derive(Deserialize)]
struct MinStep {
    #[serde(default)]
    platforms: Option<Vec<Platform>>,
    run: MinRun,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MinRun {
    One(String),
    PerPlatform(BTreeMap<String, serde::de::IgnoredAny>),
}

impl MinStep {
    fn applies(&self, p: Platform) -> bool {
        let on_platform = self.platforms.as_ref().is_none_or(|ps| ps.contains(&p));
        let has_run = match &self.run {
            MinRun::One(command) => !command.is_empty(),
            MinRun::PerPlatform(m) => m.contains_key(p.as_str()) || m.contains_key("default"),
        };
        on_platform && has_run
    }
}

fn count_recipe_steps(text: &str, platform: Platform) -> Option<u32> {
    let recipe: MinRecipe = toml::from_str(text).ok()?;
    let n = recipe.step.iter().filter(|s| s.applies(platform)).count();
    u32::try_from(n).ok()
}

async fn recipe_step_count(
    bus: &Bus,
    cache: &mut HashMap<(String, Option<u64>, Platform), Option<u32>>,
    repo: &str,
    rev: Option<u64>,
    platform: Platform,
) -> Option<u32> {
    let key = (repo.to_string(), rev, platform);
    if let Some(&cached) = cache.get(&key) {
        return cached;
    }
    let recipe_k = recipe_key(repo);
    let entry = match rev {
        Some(r) => match bus.build_get_revision(&recipe_k, r).await.ok().flatten() {
            Some(e) => Some(e),
            None => bus
                .build_get_revision(&format!("review-recipe.{repo}"), r)
                .await
                .ok()
                .flatten(),
        },
        None => bus.build_get(&recipe_k).await.ok().flatten(),
    };
    let count = entry
        .and_then(|e| String::from_utf8(e.value).ok())
        .and_then(|text| count_recipe_steps(&text, platform));
    cache.insert(key, count);
    count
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

async fn snapshot(bus: &Bus, app: &App) -> Result<BuildersResponse, hgl_ai_bus::BusError> {
    let builders: Vec<BuilderRecord> = bus.builders().await?;
    let inboxes: Vec<_> = builders
        .iter()
        .map(|b| (b.label.clone(), b.inbox.clone()))
        .collect();
    let pending: HashMap<_, _> =
        stream::iter(inboxes.into_iter().map(|(label, inbox)| async move {
            bus.builder_pending_jobs(&inbox)
                .await
                .map(|jobs| (label, jobs))
        }))
        .buffer_unordered(FETCH_CONCURRENCY)
        .try_collect()
        .await?;

    // Old active runs survive the history trim. Read the retained records regardless of
    // when a job was created. Read after the inboxes so a newly claimed run takes precedence.
    let keys = bus.build_keys("run.").await?;
    let summaries: Vec<Option<Summary>> = stream::iter(keys.into_iter().map(|key| async move {
        bus.build_get(&key)
            .await
            .map(|entry| entry.and_then(|entry| serde_json::from_slice(&entry.value).ok()))
    }))
    .buffer_unordered(FETCH_CONCURRENCY)
    .try_collect()
    .await?;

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

    let mut sleeping_labels = BTreeSet::new();
    for b in &builders {
        if !b.power.awake() {
            sleeping_labels.insert(b.label.clone());
        }
    }

    let mut recipe_cache = HashMap::new();
    let mut running_by_builder: HashMap<String, Vec<RunningBuildOut>> = HashMap::new();
    let mut queued = Vec::new();
    let mut queued_counts: HashMap<String, u64> = HashMap::new();
    let mut seen = BTreeSet::new();

    for s in summaries.iter().flatten() {
        seen.insert(s.id.as_str());
        // The owning host closes confirmed orphans in the run KV. Keep other
        // active rows even when a builder heartbeat or an inbox delivery is absent.
        if s.status.is_final() {
            continue;
        }
        let total_steps = match s.total_steps {
            Some(n) => Some(n),
            None if matches!(s.status, BuildStatus::Running | BuildStatus::Paused) => {
                recipe_step_count(bus, &mut recipe_cache, &s.repo, s.recipe_rev, s.platform).await
            }
            None => None,
        };
        let sleeping = sleeping_labels.contains(&s.host);
        let projected = project_run(s, &lookups, &trees, total_steps, sleeping);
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
    for b in builders {
        let mut running = running_by_builder.remove(&b.label).unwrap_or_default();
        running.sort_by(|a, c| {
            a.started_at
                .cmp(&c.started_at)
                .then_with(|| a.id.cmp(&c.id))
        });
        let mut queue_depth = queued_counts.get(&b.label).copied().unwrap_or(0);
        if let Some(jobs) = pending.get(&b.label) {
            for (job, enqueued) in jobs {
                if seen.insert(job.id.as_str()) {
                    queue_depth += 1;
                    queued.push(project_pending(job, &b, enqueued, &lookups, &trees));
                }
            }
        }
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
            .into_iter()
            .map(|(k, v)| (single_line(&k, 60), single_line(&v, 160)))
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
        queued,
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

    fn base_summary(id: &str) -> Summary {
        Summary {
            reused: None,
            builder_job: true,
            slot: None,
            worktree: false,
            reoffered_from: None,
            queued_ms: None,
            queue_position: None,
            source_head: None,
            checkout_sha: None,
            tree: None,
            v: BUILD_VERSION,
            id: id.into(),
            repo: "hgl-ai".into(),
            head: Some("abcdef1234567890abcdef1234567890abcdef12".into()),
            base: None,
            base_sha: None,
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
        }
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
        let count = count_recipe_steps(recipe_toml, Platform::Linux);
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
