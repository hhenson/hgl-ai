//! Durable state for the landing train. Mutations are serialized by the landing lock
//! and use the revision read with the state; a stale writer must start over.

use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize};

use crate::{Error, Result, lock::LandLock};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Train {
    pub cars: Vec<Car>,
    pub pending: Option<Pending>,
    pub left: Vec<Left>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Car {
    pub pr: u64,
    pub own: String,
    pub ready_at: String,
    pub head: String,
    pub ahead: Option<String>,
    pub merge: Option<MergeKind>,
    pub asked: Option<String>,
    pub review_asked: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeKind {
    Tool,
    Author,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub op: Operation,
    pub pr: u64,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Merge,
    Reset,
    Sendback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Left {
    pub pr: u64,
    pub why: String,
    pub at: String,
}

/// The state and the exact revision from which it was read.
pub struct Snapshot {
    pub train: Train,
    revision: u64,
}

fn key(repo: &str) -> Result<String> {
    hgl_ai_proto::build::check_repo(repo)?;
    Ok(format!("train.{repo}"))
}

pub async fn read(bus: &Bus, repo: &str) -> Result<Snapshot> {
    let Some(entry) = bus.state_get(&key(repo)?).await? else {
        return Ok(Snapshot {
            train: Train::default(),
            revision: 0,
        });
    };
    let train = serde_json::from_str(&entry.value)
        .map_err(|_| Error::Invalid("unreadable train state; refusing to overwrite it".into()))?;
    Ok(Snapshot {
        train,
        revision: entry.revision,
    })
}

/// Write only while the repository's landing lock is held and still current.
pub async fn write(bus: &Bus, repo: &str, lock: &LandLock, snapshot: &mut Snapshot) -> Result<()> {
    let expected = hgl_ai_proto::land_lock_key(repo);
    if lock.name() != expected {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    lock.confirm("train state write").await?;
    let value = serde_json::to_string(&snapshot.train)
        .map_err(|_| Error::Invalid("cannot encode train state".into()))?;
    snapshot.revision = bus
        .state_update(&key(repo)?, &value, snapshot.revision)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_pending_operations() {
        for op in [Operation::Merge, Operation::Reset, Operation::Sendback] {
            let train = Train {
                cars: vec![Car {
                    pr: 1,
                    own: "a".repeat(40),
                    ready_at: "2026-11-29T00:00:00Z".into(),
                    head: "b".repeat(40),
                    ahead: Some("c".repeat(40)),
                    merge: Some(MergeKind::Tool),
                    asked: None,
                    review_asked: None,
                }],
                pending: Some(Pending {
                    op,
                    pr: 1,
                    from: "b".repeat(40),
                    to: "c".repeat(40),
                }),
                left: vec![],
            };
            let encoded = serde_json::to_string(&train).unwrap();
            assert_eq!(serde_json::from_str::<Train>(&encoded).unwrap(), train);
        }
    }

    #[test]
    fn invalid_repository_cannot_form_a_key() {
        assert!(key("a/b").is_err());
        assert_eq!(key("hgl-ai").unwrap(), "train.hgl-ai");
    }
}
