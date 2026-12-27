//! Read old fences and singles alongside whole-train marks. Never interpret
//! an unfamiliar landing as a fence or as a collection of v1 attempts.
use super::*;
use std::collections::BTreeSet;

pub(crate) enum Mark {
    Single(Attempt),
    Train(Train),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Train {
    pub v: u64,
    pub receiver: String,
    pub nonce: String,
    pub land: Batch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Batch {
    pub by: By,
    pub base: String,
    pub tip: String,
    pub tree: String,
    pub members: Vec<Member>,
    pub evidence: Bounds,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Member {
    pub pr: u64,
    pub head: String,
    pub visit: String,
    pub merge: String,
    pub issues: Vec<u64>,
    pub facts: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Bounds {
    pub settings: String,
    pub hub: Vec<Bound>,
}

impl Mark {
    pub(crate) fn read(text: &str) -> Result<Self> {
        let body = text
            .strip_prefix("lander mark\n\n")
            .context("not a lander mark")?;
        let value: Value = serde_json::from_str(body)?;
        match value["v"].as_u64() {
            Some(1) => {
                ensure!(
                    schema::accepts("landing-attempt.v1", &value),
                    "invalid v1 mark"
                );
                Ok(Self::Single(serde_json::from_value(value)?))
            }
            Some(2) => Ok(Self::Train(Train::read(value)?)),
            _ => anyhow::bail!("unknown landing attempt version"),
        }
    }
}

impl Train {
    pub(crate) fn message(&self) -> Result<String> {
        let value = serde_json::to_value(self)?;
        Self::read(value.clone())?;
        Ok(format!("{TITLE}\n\n{value}\n"))
    }

    pub(crate) fn read(value: Value) -> Result<Self> {
        ensure!(
            schema::accepts("landing-attempt.v2", &value),
            "invalid train mark"
        );
        let train: Self = serde_json::from_value(value)?;
        let land = &train.land;
        let mut prs = BTreeSet::new();
        let mut merges = BTreeSet::new();
        ensure!(
            land.members.iter().all(|m| merges.insert(&m.merge)),
            "duplicate train merge"
        );
        ensure!(
            land.members.len() >= 2 && land.members.iter().all(|m| prs.insert(m.pr)),
            "a train needs at least two distinct pull requests and no repeats"
        );
        ensure!(
            land.members.last().is_some_and(|m| m.merge == land.tip),
            "wrong train tip"
        );
        ensure!(
            land.evidence
                .hub
                .iter()
                .any(|b| b.stream == "EVT" && b.subject == "evt.roles.receipt"),
            "the train binds no receipt events"
        );
        Ok(train)
    }

    pub(crate) fn steps(&self) -> impl Iterator<Item = (&str, &Member)> {
        std::iter::once(self.land.base.as_str())
            .chain(self.land.members.iter().map(|m| m.merge.as_str()))
            .zip(&self.land.members)
    }
}
