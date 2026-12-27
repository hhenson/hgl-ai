//! The newest automatic ticks and the passes that they started.
use super::{
    late::{Pass, Seen},
    *,
};
use crate::schema::accepts;

/// How many automatic ticks to keep for each schedule. A pass can end after
/// the next tick.
const TICKS: usize = 8;

#[derive(Serialize, Deserialize)]
struct Tick {
    id: String,
    place: u64,
    due: i64,
}

/// The unit's own records, so no contract names them (units/README.md, rule 8).
fn ticks_key(schedule: &str) -> Result<String> {
    Ok(format!("doc.coordinator.tick.{}", token(schedule)?))
}

fn daily_key(repo: &str) -> Result<String> {
    Ok(format!("doc.coordinator.daily.{}", token(repo)?))
}

/// Newest first.
fn ticks(doc: Option<&Doc>) -> Result<Vec<Tick>> {
    Ok(match doc {
        Some(d) => serde_json::from_value(d.value.clone())?,
        None => Vec::new(),
    })
}

/// Only authenticated ticks reach here. A manual one is no evidence.
pub(in crate::dispatch) async fn observe(hub: &dyn Hub, m: &Message) -> Result<()> {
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
    let key = ticks_key(b["schedule"].as_str().context("missing schedule")?)?;
    let old = hub.doc_get(&key).await?;
    let mut kept = ticks(old.as_ref())?;
    if kept.iter().any(|t| t.id == m.env.id) {
        return Ok(());
    }
    kept.push(Tick {
        id: m.env.id.clone(),
        place: m.place.seq,
        due: due.timestamp(),
    });
    kept.sort_by_key(|t| std::cmp::Reverse(t.due));
    kept.truncate(TICKS);
    save(hub, &key, old.as_ref(), json!(kept)).await
}

/// How a daily triage pass ended.
pub(in crate::dispatch) struct Ended<'a> {
    pub repo: &'a str,
    pub schedule: &'a str,
    pub place: u64,
    pub started_at: &'a str,
    pub ended_at: &'a str,
    /// Set only if it passed and its new issues were counted.
    pub count: Option<usize>,
}

/// Keep the newest pass that counts before a count-triggered one can replace
/// it. The document exists once any automatic pass has ended.
pub(in crate::dispatch) async fn ended(hub: &dyn Hub, end: Ended<'_>) -> Result<()> {
    let kept = ticks(hub.doc_get(&ticks_key(end.schedule)?).await?.as_ref())?;
    let Some(tick) = kept.iter().find(|t| t.place == end.place) else {
        return Ok(());
    };
    let key = daily_key(end.repo)?;
    let old = hub.doc_get(&key).await?;
    let before: Option<Pass> = match &old {
        Some(d) => serde_json::from_value(d.value.clone())?,
        None => None,
    };
    let pass = end.count.map(|count| Pass {
        due: tick.due,
        started_at: end.started_at.into(),
        ended_at: end.ended_at.into(),
        count: count as u64,
    });
    let newest = before.into_iter().chain(pass).max_by_key(|p| p.due);
    save(hub, &key, old.as_ref(), json!(newest)).await
}

impl Job {
    /// The newest pass that counts, if it is newer than the one known.
    pub(super) async fn seen(&self, hub: &dyn Hub, known: Option<i64>) -> Result<Seen> {
        let kept = ticks(hub.doc_get(&ticks_key(&self.schedule)?).await?.as_ref())?;
        let mut seen = Seen {
            tick: kept.first().map(|t| t.due),
            ..Seen::default()
        };
        if self.source == "triage" {
            if let Some(d) = hub.doc_get(&daily_key(&self.repo)?).await? {
                seen.newest = serde_json::from_value(d.value)?;
                seen.started = true;
            } else {
                let key = format!("doc.coordinator.triage.{}", token(&self.repo)?);
                let pass = &read(hub, &key).await?["pass"];
                seen.started =
                    pass["cause"] == "daily" && kept.iter().any(|t| pass["place"] == t.place);
            }
            return Ok(seen);
        }
        let unit = self.unit.as_deref().context("missing daily unit")?;
        let prefix = format!(
            "doc.{unit}.pass.{}.{}",
            token(&self.schedule)?,
            token(&self.repo)?
        );
        for tick in kept.iter().take_while(|t| Some(t.due) > known) {
            let pass = read(hub, &format!("{prefix}.{}", tick.id)).await?;
            if pass["repo"] != self.repo || pass["tick"] != tick.id {
                continue;
            }
            ensure!(accepts("work-pass.v1", &pass), "invalid daily result");
            seen.started = true;
            let end = &pass["ended"];
            if end.is_null() {
                continue;
            }
            ensure!(
                stamp(&end["at"]) >= stamp(&pass["started_at"]),
                "daily result ends before its start"
            );
            if end["result"] == "passed" {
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
