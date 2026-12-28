//! The newest automatic ticks and the passes that they started.
use super::{
    late::{Pass, Seen, State},
    *,
};
use crate::schema::accepts;

/// Keep at least this many automatic ticks of a schedule. A pass can end
/// after the next tick.
const TICKS: usize = 8;

#[derive(Default, Serialize, Deserialize)]
struct Ticks {
    /// Newest first.
    ticks: Vec<Tick>,
    /// The producers that began a pass of a tick which is no longer kept.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    began: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
struct Tick {
    id: String,
    due: i64,
    /// When it fired.
    at: i64,
}

/// The unit's own records, so no contract names them (units/README.md, rule 8).
fn ticks_key(schedule: &str) -> Result<String> {
    Ok(format!("doc.coordinator.tick.{}", token(schedule)?))
}

fn daily_key(repo: &str) -> Result<String> {
    Ok(format!("doc.coordinator.daily.{}", token(repo)?))
}

/// The slot of an automatic tick. A manual one is no evidence.
fn slot(m: &Message) -> Option<Time> {
    let b = &m.body;
    stamp(&b["due"]).filter(|due| {
        b["manual"] != true
            && *due <= m.env.time
            && stamp(&b["not_after"]).is_some_and(|end| end >= m.env.time)
    })
}

/// The oldest slot whose pass can still count for a row of this schedule.
fn horizon(rules: &Value, schedule: &str, now: i64) -> i64 {
    let jobs = rules["expected_work"]["jobs"].as_array();
    let longest = jobs
        .into_iter()
        .flatten()
        .filter(|j| j["schedule"] == schedule)
        .map(|j| {
            let seconds = |field: &str| whole(j[field].as_u64().unwrap_or(0));
            seconds("every_seconds").saturating_add(seconds("grace_seconds"))
        })
        .max();
    now.saturating_sub(longest.unwrap_or(0))
}

/// Only authenticated ticks reach here.
pub(in crate::dispatch) async fn observe(hub: &dyn Hub, m: &Message) -> Result<()> {
    let Some(due) = slot(m) else {
        return Ok(());
    };
    let schedule = m.body["schedule"].as_str().context("missing schedule")?;
    let key = ticks_key(schedule)?;
    let (mut kept, revision) = match crate::evidence::recover::<Ticks>(hub, &key).await? {
        Some((kept, revision)) => (kept, Some(revision)),
        None => (Ticks::default(), None),
    };
    if kept.ticks.iter().any(|t| t.id == m.env.id) {
        return Ok(());
    }
    kept.ticks.push(Tick {
        id: m.env.id.clone(),
        due: due.timestamp(),
        at: m.env.time.timestamp(),
    });
    kept.ticks.sort_by_key(|t| std::cmp::Reverse(t.due));
    let rules = read(hub, RULES).await?;
    let now = hub.clock().now().timestamp();
    let oldest = horizon(&rules, schedule, now);
    let needed = kept.ticks.partition_point(|t| t.due > oldest).max(TICKS);
    let evicted = kept.ticks.split_off(needed.min(kept.ticks.len()));
    let jobs = rules["expected_work"]["jobs"].as_array();
    let jobs = jobs.into_iter().flatten();
    let jobs: Vec<_> = jobs
        .filter_map(|j| Job::deserialize(j).ok())
        .filter(|j| j.schedule == schedule && j.source != "triage")
        .collect();
    // Only with its tick can a pass be told from any other document.
    for tick in evicted {
        let mut unread = false;
        for job in &jobs {
            if kept.began.contains(&job.producer()) {
                continue;
            }
            match job.pass(hub, &tick, now).await {
                Ok(Some(_)) => {
                    kept.began.insert(job.producer());
                }
                Ok(None) => (),
                // As long as it cannot be read, the check says so.
                Err(_) => unread = true,
            }
        }
        if unread {
            kept.ticks.push(tick);
        }
    }
    crate::evidence::save(hub, &key, revision, json!(kept)).await?;
    Ok(())
}

/// The daily triage passes of a repository.
#[derive(Default, Serialize, Deserialize)]
struct Daily {
    /// The automatic tick that began the last one: its place, schedule and slot.
    began: Option<(u64, String, i64)>,
    /// By schedule, the newest pass that counts. An earlier version also listed
    /// a schedule before any pass of it was saved, so one without a pass says
    /// nothing.
    newest: BTreeMap<String, Option<Pass>>,
    /// The schedules of which a tick is known to have started a pass that was
    /// saved. That of the last pass can be missing.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    started: BTreeSet<String>,
}

async fn daily(hub: &dyn Hub, repo: &str) -> Result<(Daily, Option<Doc>)> {
    let doc = hub.doc_get(&daily_key(repo)?).await?;
    let daily = match &doc {
        Some(d) => serde_json::from_value(d.value.clone())?,
        None => Daily::default(),
    };
    Ok((daily, doc))
}

/// Keep which tick starts this pass, before the pass is saved. The rules can
/// name another schedule by the time it ends.
pub(in crate::dispatch) async fn began(hub: &dyn Hub, repo: &str, m: &Message) -> Result<()> {
    let Some(due) = slot(m) else {
        return Ok(());
    };
    let schedule = m.body["schedule"].as_str().context("missing schedule")?;
    let (mut daily, old) = daily(hub, repo).await?;
    daily.began = Some((m.place.seq, schedule.into(), due.timestamp()));
    save(hub, &daily_key(repo)?, old.as_ref(), json!(daily)).await
}

/// Keep that the automatic pass from this place was saved, before another one
/// replaces it.
pub(in crate::dispatch) async fn started(hub: &dyn Hub, repo: &str, place: u64) -> Result<()> {
    let (mut daily, old) = daily(hub, repo).await?;
    let began = daily.began.as_ref().filter(|b| b.0 == place);
    let Some(schedule) = began.map(|b| b.1.clone()) else {
        return Ok(());
    };
    daily.started.insert(schedule);
    save(hub, &daily_key(repo)?, old.as_ref(), json!(daily)).await
}

/// Keep a pass that succeeded with a count, before a count-triggered one can
/// replace it. `place` is that of the event that started it.
pub(in crate::dispatch) async fn ended(
    hub: &dyn Hub,
    repo: &str,
    place: u64,
    (started_at, ended_at): (&str, &str),
    count: usize,
) -> Result<()> {
    let (mut daily, old) = daily(hub, repo).await?;
    let Some((_, schedule, due)) = daily.began.clone().filter(|b| b.0 == place) else {
        return Ok(());
    };
    let newest = daily.newest.entry(schedule).or_default();
    if newest.as_ref().is_none_or(|p| p.due < due) {
        *newest = Some(Pass {
            due,
            started_at: started_at.into(),
            ended_at: ended_at.into(),
            count: count as u64,
        });
    }
    save(hub, &daily_key(repo)?, old.as_ref(), json!(daily)).await
}

impl Job {
    /// Who reports the passes of this row.
    fn producer(&self) -> String {
        format!("{}/{}", self.unit.as_deref().unwrap_or_default(), self.repo)
    }

    /// The pass that this tick began, if the job's unit saved one, and whether it
    /// passed. Its times have to be in order.
    async fn pass(&self, hub: &dyn Hub, tick: &Tick, now: i64) -> Result<Option<(Value, bool)>> {
        let unit = self.unit.as_deref().context("missing daily unit")?;
        let key = format!(
            "doc.{unit}.pass.{}.{}.{}",
            token(&self.schedule)?,
            token(&self.repo)?,
            tick.id
        );
        let pass = read(hub, &key).await?;
        if pass["repo"] != self.repo || pass["tick"] != tick.id {
            return Ok(None);
        }
        ensure!(accepts("work-pass.v1", &pass), "invalid daily result");
        let started = stamp(&pass["started_at"]).context("invalid start")?;
        let started = started.timestamp();
        ensure!(tick.at <= started && started <= now, "start out of order");
        let end = &pass["ended"];
        if !end.is_null() {
            let ended = stamp(&end["at"]).context("invalid end")?.timestamp();
            ensure!(started <= ended && ended <= now, "end out of order");
        }
        let passed = end["result"] == "passed";
        Ok(Some((pass, passed)))
    }

    /// The newest pass that counts, if it is newer than the one known, and
    /// whether any began.
    pub(super) async fn seen(&self, hub: &dyn Hub, state: &State, now: i64) -> Result<Seen> {
        let known = state.newest.as_ref().map(|p| p.due);
        let Ticks { ticks, began } = match hub.doc_get(&ticks_key(&self.schedule)?).await? {
            Some(d) => crate::evidence::decode(hub, d.value).await?,
            None => Ticks::default(),
        };
        let mut seen = Seen {
            tick: ticks.first().map(|t| t.due),
            ..Seen::default()
        };
        if self.source == "triage" {
            let (mut daily, _) = daily(hub, &self.repo).await?;
            seen.newest = daily.newest.remove(&self.schedule).flatten();
            // The tick is kept before its pass is saved, so that has to be there.
            seen.started = seen.newest.is_some()
                || daily.started.contains(&self.schedule)
                || match &daily.began {
                    Some((place, schedule, _)) if *schedule == self.schedule => {
                        triage::began(hub, &self.repo, *place).await?
                    }
                    _ => false,
                };
            return Ok(seen);
        }
        ensure!(self.unit.is_some(), "missing daily unit");
        seen.started = began.contains(&self.producer());
        for tick in ticks.iter().take_while(|t| Some(t.due) > known) {
            let Some((pass, passed)) = self.pass(hub, tick, now).await? else {
                continue;
            };
            seen.started = true;
            if passed {
                let end = &pass["ended"];
                seen.newest = Some(Pass {
                    due: tick.due,
                    started_at: serde_json::from_value(pass["started_at"].clone())?,
                    ended_at: serde_json::from_value(end["at"].clone())?,
                    count: serde_json::from_value(end["count"].clone())?,
                });
                break;
            }
        }
        Ok(seen)
    }
}
