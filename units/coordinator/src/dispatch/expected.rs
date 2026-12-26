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

fn observed(schedule: &str) -> Result<String> {
    Ok(format!("doc.coordinator.tick.{}", token(schedule)?))
}

/// Only authenticated ticks reach here. A heartbeat, a manual trigger or
/// redelivery of an older slot cannot move the automatic schedule forward.
pub(super) async fn observe(hub: &dyn Hub, m: &Message) -> Result<()> {
    let b = &m.body;
    let Some(due) = stamp(&b["due"]) else {
        return Ok(());
    };
    if b["manual"] == true
        || due > m.env.time
        || stamp(&b["not_after"]).is_none_or(|end| end < m.env.time)
    {
        return Ok(());
    }
    let key = observed(b["schedule"].as_str().context("missing schedule")?)?;
    let old = hub.doc_get(&key).await?;
    if old
        .as_ref()
        .and_then(|d| stamp(&d.value["due"]))
        .is_some_and(|held| held >= due)
    {
        return Ok(());
    }
    save(
        hub,
        &key,
        old.as_ref(),
        json!({"id":m.env.id,"place":m.place.seq,"due":b["due"],"at":utc_stamp(m.env.time)}),
    )
    .await
}

fn daily(repo: &str) -> Result<String> {
    Ok(format!("doc.coordinator.daily.{}", token(repo)?))
}

/// Keep the result before a count-triggered pass can replace it. A cut before
/// the pass document is saved replays this write with the same EVT place.
pub(super) async fn ended(hub: &dyn Hub, repo: &str, place: u64, result: Value) -> Result<()> {
    let key = daily(repo)?;
    let old = hub.doc_get(&key).await?;
    if old
        .as_ref()
        .and_then(|d| d.value["place"].as_u64())
        .is_some_and(|held| held >= place)
    {
        return Ok(());
    }
    save(hub, &key, old.as_ref(), result).await
}

impl Job {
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

    async fn status(
        &self,
        hub: &dyn Hub,
        doc: &Value,
        rules: &Rules,
        duplicate: bool,
        now: Time,
    ) -> Result<Value> {
        let mut row = json!({"repo":self.repo,"schedule":self.schedule,"due":self.first_due,"state":"off","missing_tick":false});
        if !duplicate && !self.enabled {
            return Ok(row);
        }
        let problem = if duplicate {
            Some("rule")
        } else {
            self.problem(doc, rules)
        };
        if let Some(p) = problem {
            row["problem"] = json!(p);
        }
        let Some(first) = parse_stamp(&self.first_due) else {
            row["problem"] = json!("rule");
            row["state"] = json!("never_started");
            return Ok(row);
        };
        if now < first {
            row["state"] = json!("not_due");
            return Ok(row);
        }
        // Compute the slot from the independent anchor, never from the last
        // observation. Even a restart with no scheduler must see it.
        let elapsed = (now - first).num_seconds() as u64;
        let period = self.every_seconds.max(1);
        let tick = read(hub, &observed(&self.schedule)?).await?;
        // Do not clear an old alarm merely because a new grace window
        // opened. A new automatic tick may provide evidence immediately.
        let current = first + Duration::seconds((elapsed - elapsed % period) as i64);
        let expired = elapsed.saturating_sub(self.grace_seconds);
        let due = if stamp(&tick["due"]) == Some(current) {
            current
        } else {
            first + Duration::seconds((expired - expired % period) as i64)
        };
        row["due"] = json!(utc_stamp(due));
        let seen = stamp(&tick["due"]) == Some(due);
        let late = (now - due).num_seconds() as u64 >= self.grace_seconds;
        row["missing_tick"] = json!(!seen && late);
        let pass = if seen && problem.is_none() {
            match self.pass(hub, &tick).await {
                Ok(pass) => pass,
                Err(_) => {
                    row["problem"] = json!("evidence");
                    Value::Null
                }
            }
        } else {
            Value::Null
        };
        if let Some(started) = stamp(&pass["started_at"])
            .filter(|at| *at >= due && *at <= now && Some(*at) >= stamp(&tick["at"]))
        {
            row["started_at"] = pass["started_at"].clone();
            if let Some(end) = stamp(&pass["ended_at"]).filter(|at| *at >= started && *at <= now) {
                row["ended_at"] = json!(utc_stamp(end));
                if let Some(count) = pass["count"].as_u64() {
                    row["count"] = json!(count);
                }
                row["state"] = match pass["result"].as_str() {
                    Some("passed") if row["count"].is_u64() => json!("completed"),
                    Some("failed") => json!("failed"),
                    _ => {
                        row["problem"] = json!("evidence");
                        json!("overdue")
                    }
                };
            } else {
                row["state"] = if late {
                    json!("overdue")
                } else {
                    json!("running")
                };
            }
        } else {
            if !pass.is_null() {
                row["problem"] = json!("evidence");
            }
            row["state"] = if !late && row["problem"].is_null() {
                json!("not_due")
            } else {
                json!("never_started")
            };
        }
        Ok(row)
    }
}

async fn report(hub: &dyn Hub, doc: &Doc, now: Time) -> Result<Value> {
    let configured = &doc.value["expected_work"]["jobs"];
    let mut rows = Vec::new();
    if !configured.is_null() {
        ensure!(
            crate::schema::accepts_at(
                "doc.rules.v2",
                "#/properties/expected_work",
                &doc.value["expected_work"]
            ),
            "invalid expected work"
        );
        let jobs: Vec<Job> = serde_json::from_value(configured.clone())?;
        let rules: Rules = serde_json::from_value(doc.value.clone())?;
        let mut by_key = BTreeMap::new();
        for job in jobs {
            let key = (job.repo.clone(), job.schedule.clone());
            by_key
                .entry(key)
                .and_modify(|(_, duplicate)| *duplicate = true)
                .or_insert((job, false));
        }
        for (_, (job, duplicate)) in by_key {
            let mut row = job.status(hub, &doc.value, &rules, duplicate, now).await?;
            // An earlier start makes a missing later pass overdue. Preserve that
            // distinction across any number of empty observations and restarts.
            let key = format!(
                "doc.coordinator.started.{}.{}",
                token(&job.repo)?,
                token(&job.schedule)?
            );
            let known = hub.doc_get(&key).await?;
            let identity = json!({"since":job.first_due,"source":job.source,"unit":job.unit});
            if row["started_at"].is_string() {
                save(hub, &key, known.as_ref(), identity).await?;
            } else if row["state"] == "never_started" && known.is_some_and(|d| d.value == identity)
            {
                row["state"] = json!("overdue");
            }
            rows.push(row);
        }
    }
    Ok(json!({"checked_at":utc_stamp(now),"rules_revision":doc.revision.0,"jobs":rows}))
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
        && rows.is_some_and(|rows| rows.len() == jobs.len())
        && stamp(&saved["checked_at"]).is_some_and(|at| {
            at <= now
                && (now - at).num_seconds() as u64
                    <= seconds(&doc, "check_seconds", 60).saturating_mul(2)
        });
    let mut warn = !fresh;
    let mut detail = Vec::new();
    let rules: Rules = serde_json::from_value(doc.value.clone())?;
    for job in jobs {
        let job: Job = serde_json::from_value(job.clone())?;
        let row = rows
            .into_iter()
            .flatten()
            .find(|r| r["repo"] == job.repo && r["schedule"] == job.schedule);
        let row = match row {
            Some(row) if fresh => row.clone(),
            _ => job.status(hub, &doc.value, &rules, false, now).await?,
        };
        let unhealthy = row["problem"].is_string()
            || row["missing_tick"] == true
            || matches!(
                row["state"].as_str(),
                Some("failed" | "overdue" | "never_started")
            );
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
    pub(super) revision: Revision,
    at: i64,
    rules: bool,
}

impl Offer {
    pub(super) fn new(doc: &Doc, event: &Message, now: Time) -> Self {
        let rules = event.env.kind == "evt.rules.changed";
        // A queued wake can be much older than its delivery.
        let at = if rules { now } else { event.env.time };
        Self {
            revision: doc.revision,
            at: at.timestamp(),
            rules,
        }
    }

    pub(super) fn repeats(self, last: &Self, doc: &Doc) -> bool {
        self.revision == last.revision
            && (self.rules
                || (last.rules
                    && (self.at.saturating_sub(last.at).max(0) as u64)
                        < seconds(doc, "progress_seconds", 300)))
    }
}

/// A process starts with a fresh admission pass. The normal event consumer
/// owns the reservation journal and the existing retry timers.
#[derive(Default)]
pub struct Monitor {
    last: Option<Time>,
    paused: bool,
    followed: BTreeSet<String>,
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
        let paused = doc.value["tasks_in_hand"] == 0;
        let due = self.last.is_none_or(|last| {
            (now - last).num_seconds() >= 0 && (now - last).num_seconds() as u64 >= progress
        });
        let mut causes = BTreeSet::new();
        let snapshot = report(hub, &doc, now).await?;
        let old = hub.doc_get(REPORT).await?;
        if old.is_some() || !snapshot["jobs"].as_array().unwrap().is_empty() {
            save(hub, REPORT, old.as_ref(), snapshot.clone()).await?;
        }
        alerts::jobs(&snapshot, &mut causes);
        let reading = Reading::new(kept, tuning);
        if paused {
            causes.insert(alerts::Alert::Pause);
        }
        if let Some((rows, at)) = reading.rows(hub).await? {
            let tasks = reading.slots(hub, &mut Snapshot::default()).await?;
            let rules: Rules = serde_json::from_value(doc.value.clone())?;
            let mut waiting = false;
            for row in rows {
                let mut held = false;
                if !row.questions.is_empty() || row.wants_room {
                    let questions = row.asks_owner(hub, &reading).await?;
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
                    || row.awaits.is_some()
                    || row.pending.is_some()
                    || row.begun()
                    || row.work.ended
                {
                    continue;
                }
                for state in tasks.of(&row.task) {
                    let v = &state.value;
                    if !v["queue"].is_object()
                        || v["withdrawn"] == true
                        || v.get("closed_at").is_some()
                        || v.get("landed").is_some()
                    {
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
                        && (now - state.created).num_seconds().max(0) as u64 >= progress
                    {
                        causes.insert(alerts::Alert::Progress {
                            repo: row.task.repo.clone(),
                            issue: row.task.issue,
                        });
                    }
                }
            }
            if waiting && (self.paused != paused || due) {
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
        alerts::reconcile(hub, causes).await?;
        if self.paused || due {
            self.last = Some(now);
        }
        self.paused = paused;
        Ok(seconds(&doc, "check_seconds", 60).min(progress))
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
    let mut wait = 60;
    loop {
        tuning.refresh();
        if changes.is_none() {
            changes = hub.doc_watch(RULES).await.ok();
        }
        let start = clock.now();
        match Box::pin(monitor.check(hub.as_ref(), &kept, tuning.get())).await {
            Ok(interval) => {
                wait = interval;
                failed = false;
            }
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
        let at = i64::try_from(wait)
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
