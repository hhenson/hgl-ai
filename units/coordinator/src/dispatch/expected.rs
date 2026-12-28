//! Expected work (#5874). Only the event consumer offers work. The independent
//! observer can request an admission pass, never a bind, turn, gate or landing.
use super::*;
use chrono::Duration;
use hgl_ai_kit::{
    Doc, Draft, Time,
    clock::{parse_stamp, utc_stamp},
    hub::key_token,
};
use serde_json::json;
use std::sync::Arc;

mod alerts;
mod evidence;
mod late;

pub(super) use evidence::{began, ended, observe};

const REPORT: &str = "doc.coordinator.work";
pub(super) const RECHECK: &str = "recheck-queue";

#[derive(Deserialize, Debug)]
struct Job {
    repo: String,
    schedule: String,
    source: String,
    unit: Option<String>,
    enabled: bool,
    first_due: String,
    every_seconds: u64,
    grace_seconds: u64,
}

fn stamp(v: &Value) -> Option<Time> {
    parse_stamp(v.as_str()?)
}

fn token(part: &str) -> Result<String> {
    key_token(part).map_err(anyhow::Error::msg)
}

async fn save(hub: &dyn Hub, key: &str, old: Option<&Doc>, value: Value) -> Result<()> {
    match old {
        Some(d) if d.value == value => (),
        Some(d) => {
            hub.doc_update(key, value, d.revision).await?;
        }
        None => {
            hub.doc_create(key, value).await?;
        }
    }
    Ok(())
}

async fn read(hub: &dyn Hub, key: &str) -> Result<Value> {
    Ok(hub.doc_get(key).await?.map(|d| d.value).unwrap_or_default())
}

impl Job {
    fn alert(&self, cause: &str) -> alerts::Alert {
        alerts::Alert::Job {
            cause: cause.into(),
            repo: self.repo.clone(),
            schedule: self.schedule.clone(),
        }
    }

    fn problem(&self, doc: &Value, rules: &Rules) -> Option<&'static str> {
        if !doc["repos"]
            .as_array()
            .is_some_and(|repos| repos.iter().any(|r| r == &self.repo))
        {
            return Some("repository");
        }
        if self.source == "triage" {
            if !rules.triage.repos.contains(&self.repo) || self.schedule != rules.triage.schedule {
                return Some("rule");
            }
            if triage::seat(rules).is_err() {
                return Some("seat");
            }
        }
        let schedule = &doc["schedules"][&self.schedule];
        (schedule["name"] != self.schedule
            || !crate::schema::accepts_at(
                "doc.rules.v2",
                "#/properties/schedules/additionalProperties",
                schedule,
            ))
        .then_some("schedule")
    }
}

fn key(schedule: &str, repo: &str) -> String {
    format!("{schedule}/{repo}")
}

fn whole(seconds: u64) -> i64 {
    i64::try_from(seconds).unwrap_or(i64::MAX)
}

/// One expected row at this check.
struct Checked {
    job: Job,
    problem: Option<&'static str>,
    set: late::Settings,
    state: late::State,
    opens: bool,
}

impl Checked {
    fn cause(&self) -> &'static str {
        if self.state.started || self.state.newest.is_some() {
            "overdue"
        } else {
            "never_started"
        }
    }

    fn row(&self, now: i64) -> Value {
        let (job, set, state) = (&self.job, &self.set, &self.state);
        let slots = (now - set.first).max(0) / set.period;
        let due = Time::from_timestamp(set.first + slots * set.period, 0)
            .map_or_else(|| job.first_due.clone(), utc_stamp);
        let mut row = json!({"repo":job.repo,"schedule":job.schedule,"state":"off",
            "due":due,"missing_tick":state.tick_late});
        let problem = self
            .problem
            .or(state.unread.filter(|_| job.enabled).map(|_| "evidence"));
        if let Some(problem) = problem {
            row["problem"] = json!(problem);
        } else if !job.enabled {
            return row;
        }
        row["state"] = json!(match state.current(now, set) {
            _ if state.late => self.cause(),
            Some(pass) if problem.is_none() => {
                row["started_at"] = json!(pass.started_at);
                row["ended_at"] = json!(pass.ended_at);
                row["count"] = json!(pass.count);
                "completed"
            }
            _ => "not_due",
        });
        row
    }
}

/// Name the alert of each late row. While every row of a schedule is late, one
/// alert of the schedule stands for all of them, and takes over from their own.
fn name_alerts(rows: &mut [Checked]) {
    let schedules: BTreeSet<_> = rows.iter().map(|r| r.job.schedule.clone()).collect();
    for schedule in schedules {
        let of = |r: &&mut Checked| r.job.schedule == schedule;
        let mut group: Vec<_> = rows.iter_mut().filter(of).collect();
        let on = || group.iter().filter(|r| r.set.on);
        let several = on().count() > 1;
        let no_tick = on().all(|r| r.state.tick_late);
        let shared = (on().all(|r| r.state.late) && (several || no_tick)).then(|| {
            let mut open = group.iter().filter_map(|r| r.state.open.clone());
            open.find(alerts::Alert::shared).unwrap_or_else(|| {
                let schedule = schedule.clone();
                if no_tick {
                    alerts::Alert::MissingTick { schedule }
                } else {
                    alerts::Alert::Schedule { schedule }
                }
            })
        });
        for r in group.iter_mut().filter(|r| r.set.on) {
            if r.opens || several && shared.is_some() {
                let own = || r.job.alert(r.cause());
                r.state.open = Some(shared.clone().unwrap_or_else(own));
            }
        }
    }
}

/// Decide each row, and add the alerts that stand for them.
async fn report(
    hub: &dyn Hub,
    doc: &Doc,
    now: Time,
    states: &mut BTreeMap<String, late::State>,
    causes: &mut alerts::Causes,
) -> Result<Value> {
    let configured = &doc.value["expected_work"]["jobs"];
    let mut before = std::mem::take(states);
    let mut rows: Vec<Checked> = Vec::new();
    let at = now.timestamp();
    if !configured.is_null() {
        ensure!(
            crate::schema::accepts_at(
                "doc.rules.v2",
                "#/properties/expected_work",
                &doc.value["expected_work"]
            ),
            "invalid expected work"
        );
        let configured: Vec<Job> = serde_json::from_value(configured.clone())?;
        let rules: Rules = serde_json::from_value(doc.value.clone())?;
        // Conflicting entries are a fault of the rules. The work is still
        // checked, by an entry that expects it.
        let mut jobs: Vec<(Job, bool)> = Vec::new();
        for job in configured {
            let twin = jobs
                .iter_mut()
                .find(|(j, _)| j.repo == job.repo && j.schedule == job.schedule);
            match twin {
                Some((first, conflict)) => {
                    *conflict = true;
                    if job.enabled && !first.enabled {
                        *first = job;
                    }
                }
                None => jobs.push((job, false)),
            }
        }
        for (job, conflict) in jobs {
            let first = parse_stamp(&job.first_due);
            let set = late::Settings {
                first: first.map_or(i64::MAX, |t| t.timestamp()),
                period: whole(job.every_seconds.max(1)),
                grace: whole(job.grace_seconds),
                on: job.enabled && rules.tasks_in_hand != Some(0),
            };
            let state = before
                .remove(&key(&job.schedule, &job.repo))
                .unwrap_or_default()
                .from(&format!(
                    "{}/{}",
                    job.source,
                    job.unit.as_deref().unwrap_or_default()
                ));
            let known = state.newest.as_ref().map(|p| p.due);
            let seen = job.seen(hub, known, at).await.map_err(|_| ());
            let (state, action) = late::decide(state, seen, at, &set);
            let problem = if conflict {
                Some("rule")
            } else if job.enabled {
                job.problem(&doc.value, &rules)
                    .or(first.is_none().then_some("rule"))
            } else {
                None
            };
            rows.push(Checked {
                problem,
                opens: action == Some(late::Action::Open),
                job,
                set,
                state,
            });
        }
    }
    name_alerts(&mut rows);
    for r in &rows {
        causes.extend(r.state.open.clone());
        if r.state.blind {
            causes.insert(r.job.alert("evidence"));
        }
        states.insert(key(&r.job.schedule, &r.job.repo), r.state.clone());
    }
    let rows: Vec<_> = rows.iter().map(|r| r.row(at)).collect();
    Ok(json!({"checked_at":utc_stamp(now),"rules_revision":doc.revision.0,"jobs":rows}))
}

fn pairs(rows: &[Value]) -> BTreeSet<(&str, &str)> {
    rows.iter()
        .filter_map(|r| Some((r["repo"].as_str()?, r["schedule"].as_str()?)))
        .collect()
}

pub(super) async fn health(hub: &dyn Hub, triage: &mut Check) -> Result<Option<Check>> {
    let Some(doc) = hub.doc_get(RULES).await? else {
        return Ok(None);
    };
    let Some(jobs) = doc.value["expected_work"]["jobs"]
        .as_array()
        .filter(|j| !j.is_empty())
    else {
        return Ok(None);
    };
    let now = hub.clock().now();
    let saved = read(hub, REPORT).await?;
    let rows = saved["jobs"].as_array();
    let fresh = crate::schema::accepts("doc.coordinator.work.v1", &saved)
        && saved["rules_revision"] == doc.revision.0
        && rows.is_some_and(|rows| {
            let expected = pairs(jobs);
            rows.len() == expected.len() && pairs(rows) == expected
        })
        && stamp(&saved["checked_at"]).is_some_and(|at| {
            at <= now
                && (now - at).num_seconds() as u64
                    <= seconds(&doc, "check_seconds", 60).saturating_mul(2)
        });
    let mut warn = !fresh;
    let mut detail = Vec::new();
    let mut shown = BTreeSet::new();
    for job in jobs {
        let job: Job = serde_json::from_value(job.clone())?;
        if !shown.insert(key(&job.schedule, &job.repo)) {
            continue;
        }
        let row = rows
            .into_iter()
            .flatten()
            .find(|r| r["repo"] == job.repo && r["schedule"] == job.schedule);
        let row = row.filter(|_| fresh).unwrap_or(&Value::Null);
        let unhealthy = row["problem"].is_string()
            || row["missing_tick"] == true
            || matches!(row["state"].as_str(), Some("overdue" | "never_started"));
        warn |= unhealthy;
        let mut line = format!(
            "{} {} {}",
            job.repo,
            job.schedule,
            row["state"].as_str().unwrap_or("unknown")
        );
        if let Some(problem) = row["problem"].as_str() {
            line += &format!(" (missing or invalid {problem})");
        }
        if row["missing_tick"] == true {
            line += " missing tick";
        }
        if let Some(count) = row["count"].as_u64() {
            line += &format!(" count {count}");
        }
        if job.source == "triage" && (unhealthy || !fresh && job.enabled) {
            *triage = Check::warn("triage", &line, "check triage rules and schedule");
        }
        detail.push(line);
    }
    if !fresh {
        detail.push("no current check".into());
    }
    let detail = detail.join(", ");
    Ok(Some(if warn {
        Check::warn("expected-work", detail, "check rules and job results")
    } else {
        Check::ok("expected-work", detail)
    }))
}

fn seconds(doc: &Doc, field: &str, default: u64) -> u64 {
    doc.value["expected_work"][field]
        .as_u64()
        .filter(|n| *n != 0)
        .unwrap_or(default)
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Offer {
    revision: Revision,
    at: i64,
}

impl Offer {
    pub(super) fn new(doc: &Doc, now: Time) -> Self {
        Self {
            revision: doc.revision,
            at: now.timestamp(),
        }
    }

    pub(super) fn repeats(&self, event: &Message, doc: &Doc) -> bool {
        // Two old wakes can both read the resumed revision. Only a wake
        // issued a progress interval after the actual offer can retry it.
        self.revision == doc.revision
            && (event.env.kind == "evt.rules.changed"
                || (event.env.time.timestamp().saturating_sub(self.at).max(0) as u64)
                    < seconds(doc, "progress_seconds", 300))
    }
}

/// A process starts with a fresh admission pass. The normal event consumer
/// owns the reservation journal and the existing retry timers.
#[derive(Default)]
pub struct Monitor {
    last: Option<Time>,
    paused: bool,
    followed: BTreeSet<String>,
    /// Seconds between checks by the last rules read, whatever else failed.
    interval: Option<u64>,
}

impl Monitor {
    pub fn new(landing: &crate::LandingSettings) -> Self {
        Self {
            followed: landing.followed_repos(),
            ..Default::default()
        }
    }

    pub async fn check(
        &mut self,
        hub: &dyn Hub,
        kept: &Kept,
        tuning: crate::Tuning,
    ) -> Result<u64> {
        let Some(doc) = hub.doc_get(RULES).await? else {
            return Ok(60);
        };
        let now = hub.clock().now();
        let progress = seconds(&doc, "progress_seconds", 300);
        let interval = seconds(&doc, "check_seconds", 60).min(progress);
        self.interval = Some(interval);
        let paused = doc.value["tasks_in_hand"] == 0;
        let due = self.last.is_none_or(|last| {
            (now - last).num_seconds() >= 0 && (now - last).num_seconds() as u64 >= progress
        });
        let (ledger, revision) = alerts::load(hub).await?;
        let mut rows = ledger.rows.clone();
        let mut causes = alerts::Causes::new();
        let snapshot = report(hub, &doc, now, &mut rows, &mut causes).await?;
        if paused {
            causes.insert(alerts::Alert::Pause);
        }
        // A queue that cannot be read holds back no decision about a row. What
        // stood for the queue stays.
        let changed = self.paused != paused || due;
        let reading = Reading::new(kept, tuning);
        let queue = self
            .queue(hub, &reading, &ledger, (&doc, now), changed)
            .await;
        let (failed, open, idle) = match queue {
            Ok((open, idle)) => (None, open, idle),
            Err(e) => (Some(e), ledger.queue(), ledger.idle.clone()),
        };
        causes.extend(open);
        ledger
            .reconcile(hub, revision, (rows, idle), causes)
            .await?;
        let old = hub.doc_get(REPORT).await?;
        if old.is_some() || !snapshot["jobs"].as_array().unwrap().is_empty() {
            save(hub, REPORT, old.as_ref(), snapshot).await?;
        }
        if let Some(e) = failed {
            return Err(e);
        }
        if changed {
            self.last = Some(now);
        }
        self.paused = paused;
        Ok(interval)
    }

    /// What holds back the queue, and since when each task waits for no known
    /// cause. If tasks wait and `changed`, ask for one admission pass.
    async fn queue(
        &self,
        hub: &dyn Hub,
        reading: &Reading,
        ledger: &alerts::Ledger,
        (doc, now): (&Doc, Time),
        changed: bool,
    ) -> Result<(alerts::Causes, alerts::Idle)> {
        let progress = seconds(doc, "progress_seconds", 300);
        let paused = doc.value["tasks_in_hand"] == 0;
        let mut causes = alerts::Causes::new();
        let mut idle = alerts::Idle::new();
        if let Some((waits, at)) = reading.rows(hub).await? {
            let tasks = reading.slots(hub, &mut Snapshot::default()).await?;
            let rules: Rules = serde_json::from_value(doc.value.clone())?;
            let mut waiting = false;
            for row in waits {
                let mut held = false;
                if !row.questions.is_empty() || row.wants_room {
                    let questions = row.asks_owner(hub, reading).await?;
                    for q in &questions {
                        causes.insert(alerts::Alert::OwnerQuestion {
                            question: q.id.clone(),
                        });
                    }
                    held = !questions.is_empty();
                    if held && questions == row.questions {
                        continue;
                    }
                }
                if !row.eligible(&rules, self.followed.contains(&row.task.repo))
                    || row.begun()
                    || row.work.ended
                {
                    continue;
                }
                let task = row.task.key();
                let progress_alert = alerts::Alert::Progress {
                    repo: row.task.repo.clone(),
                    issue: row.task.issue,
                };
                let before = ledger.idle.get(&task).copied();
                let offered = row.awaits.is_some() || row.pending.is_some();
                for state in tasks.of(&row.task) {
                    let v = &state.value;
                    if !v["queue"].is_object()
                        || v["withdrawn"] == true
                        || v.get("closed_at").is_some()
                        || v.get("landed").is_some()
                    {
                        continue;
                    }
                    if offered {
                        // An offer under way is no progress until it binds.
                        if let Some(since) = before.filter(|_| !paused && !held) {
                            idle.insert(task.clone(), since);
                            if ledger.is_open(&progress_alert) {
                                causes.insert(progress_alert.clone());
                            }
                        }
                        continue;
                    }
                    // Old versions parked a zero limit as an owner wait.
                    // Admission can correct it and register new questions
                    // even while starting a worker is impossible.
                    waiting |= held || !paused || row.parked != Some(For::Pause);
                    if paused || held {
                        continue;
                    }
                    if row.parked == Some(For::Room) {
                        let repo = row.repo_full.then(|| row.task.repo.clone());
                        causes.insert(alerts::Alert::Capacity { repo });
                    } else if row.parked.is_none()
                        || row
                            .refused_offers
                            .iter()
                            .any(|offer| offer.revision.0 == doc.revision)
                    {
                        // A refusal also writes the task document, so its
                        // time counts only at first.
                        let since = before.unwrap_or(state.created.timestamp());
                        idle.insert(task.clone(), since);
                        if now.timestamp().saturating_sub(since).max(0) as u64 >= progress {
                            causes.insert(progress_alert.clone());
                        }
                    }
                }
            }
            if waiting && changed {
                // Replay the very same wake after an uncertain publish. A
                // later period or a changed pool can ask for a fresh reading.
                let slot = now.timestamp().max(0) as u64 / progress;
                let id = format!("queue-{}-{}-{slot}", doc.revision.0, at.0);
                let body = json!({"trigger":0,"rule":RECHECK,"action":"again","state":"not-acted",
                        "to":null,"candidates":[],"reason":"recheck the waiting queue through admission"});
                let draft = Draft::new("evt.coordinator.decision", body).v(2).id(id);
                if routing::published(hub, &draft, None).await?.is_none() {
                    hub.publish(draft).await?;
                }
            }
        }
        Ok((causes, idle))
    }
}

/// This service has no scheduler dependency. Reopen a broken watch and
/// retry an interrupted check, including unsent alert transitions.
pub async fn watch(
    mut monitor: Monitor,
    hub: Arc<dyn Hub>,
    tuning: crate::Live,
    kept: Kept,
) -> std::convert::Infallible {
    let clock = hub.clock();
    let mut changes = None;
    let mut failed = false;
    loop {
        tuning.refresh();
        if changes.is_none() {
            changes = hub.doc_watch(RULES).await.ok();
        }
        let start = clock.now();
        match Box::pin(monitor.check(hub.as_ref(), &kept, tuning.get())).await {
            Ok(_) => failed = false,
            Err(e) => {
                if !failed {
                    let why = crate::redact::single_line(
                        &format!("{e:#}"),
                        tuning.get().escalation_bytes,
                    );
                    eprintln!("coordinator: expected work check failed: {why}");
                }
                failed = true;
            }
        }
        let at = i64::try_from(monitor.interval.unwrap_or(60))
            .ok()
            .and_then(Duration::try_seconds)
            .and_then(|d| start.checked_add_signed(d))
            .unwrap_or(Time::MAX_UTC);
        let Some(stream) = changes.as_mut() else {
            clock.until(at).await;
            continue;
        };
        tokio::select! {
            _ = clock.until(at) => (),
            doc = stream.next() => {
                if !matches!(doc,Some(Ok(_))) {
                    changes = None;
                    clock.until(at).await;
                }
            }
        }
    }
}
