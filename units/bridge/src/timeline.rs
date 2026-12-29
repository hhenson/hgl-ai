use super::*;
use bindings::list;
use kit::{HubError, hub::key_token};

/// What state's timeline of the task says there was, also where the hub shows it no more.
pub(super) struct Line {
    pub through: u64,
    /// Each event on the task.
    pub rows: Vec<Row>,
}

pub(super) struct Row {
    pub place: u64,
    pub id: String,
    pub kind: String,
    /// When the hub took it.
    pub at: Time,
}

impl Line {
    /// The part `n` of the timeline at `key`, where it is by its contract and of the task.
    async fn part(bus: &Bus, task: &Value, key: &str, n: u64) -> Result<Option<Value>> {
        let doc = match n {
            1 => bus.hub.doc_get(key).await,
            _ => bus.hub.doc_get(&format!("{key}.{n}")).await,
        };
        let doc = match doc {
            Err(HubError::Invalid(_)) => None,
            doc => doc?,
        };
        let ours = |value: &Value| {
            bus.check("doc.state.timeline.v1", value).is_ok()
                && value["repo"] == task["repo"]
                && value["issue"] == task["issue"]
                && value["part"].as_u64().unwrap_or(1) == n
        };
        Ok(doc.map(|doc| doc.value).filter(ours))
    }

    /// None: state has none of the task, or not a whole one now.
    pub async fn read(bus: &Bus, task: &Value) -> Result<Option<Self>> {
        let (Some(repo), Some(issue)) = (task["repo"].as_str(), task["issue"].as_u64()) else {
            return Ok(None);
        };
        let repo = key_token(repo).map_err(anyhow::Error::msg)?;
        let key = format!("doc.state.timeline.{repo}.{issue}");
        let Some(first) = Self::part(bus, task, &key, 1).await? else {
            return Ok(None);
        };
        let mut parts = vec![first.clone()];
        for n in 2..=first["parts"].as_u64().unwrap_or(1) {
            let Some(next) = Self::part(bus, task, &key, n).await? else {
                return Ok(None);
            };
            parts.push(next);
        }
        // The first part is written last.
        if Self::part(bus, task, &key, 1).await?.as_ref() != Some(&first) {
            return Ok(None);
        }
        let rows = parts.iter().flat_map(|part| list(part, "rows"));
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let rows = rows.filter_map(|row| {
            Some(Row {
                place: row["place"].as_u64()?,
                id: text(&row["id"]),
                kind: text(&row["kind"]),
                at: kit::clock::parse_stamp(row["at"].as_str()?)?,
            })
        });
        Ok(Some(Self {
            through: first["folded"]["place"].as_u64().context("missing place")?,
            rows: rows.collect(),
        }))
    }
}
