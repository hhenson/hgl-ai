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
    /// Of v7 and v9 alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<scoped::Mode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_labels: Option<Vec<String>>,
    pub by: By,
    pub base: String,
    pub tip: String,
    pub tree: String,
    pub members: Vec<Member>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<Vec<GatePass>>,
    pub evidence: Bounds,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GatePass {
    pub unit: String,
    pub platform: String,
    pub build: u64,
    pub verdict: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Member {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judged: Option<Value>,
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
    pub(crate) fn nonce(&self) -> &str {
        match self {
            Self::Single(attempt) => &attempt.nonce,
            Self::Train(train) => &train.nonce,
        }
    }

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
                let mut value = value;
                if let Some(land) = value.get_mut("land").and_then(Value::as_object_mut) {
                    // An extension of v1 with one of these names says nothing of a scope.
                    land.remove("repo");
                    land.remove("issue");
                }
                Ok(Self::Single(serde_json::from_value(value)?))
            }
            Some(scoped::SINGLE) => {
                ensure!(
                    schema::accepts("landing-attempt.v6", &value)
                        && ["mode", "gate", "waiver", "members"]
                            .iter()
                            .all(|key| value["land"].get(key).is_none()),
                    "invalid v6 mark"
                );
                let attempt: Attempt = serde_json::from_value(value)?;
                attempt.check_scope()?;
                Ok(Self::Single(attempt))
            }
            Some(2 | 4 | 5 | scoped::TRAIN | scoped::ONE) => Ok(Self::Train(Train::read(value)?)),
            _ => anyhow::bail!("unknown landing attempt version"),
        }
    }
}

impl Train {
    pub(crate) fn message(&self) -> Result<String> {
        let value = serde_json::to_value(self)?;
        ensure!(Self::read(value.clone())? == *self, "wrong gate version");
        Ok(format!("{TITLE}\n\n{value}\n"))
    }

    pub(crate) fn read(mut value: Value) -> Result<Self> {
        let (schema, minimum) = match value["v"].as_u64() {
            Some(2) => ("landing-attempt.v2", 2),
            Some(4) => ("landing-attempt.v4", 1),
            Some(5) => ("landing-attempt.v5", 1),
            // Its mode says whether one member is enough.
            Some(scoped::TRAIN) => ("landing-attempt.v7", 1),
            Some(scoped::ONE) => ("landing-attempt.v9", 1),
            _ => anyhow::bail!("unknown train version"),
        };
        ensure!(schema::accepts(schema, &value), "invalid train mark");
        // An unknown v2 extension cannot turn a repository gate into a unit gate.
        if value["v"] == 2 {
            value["land"]
                .as_object_mut()
                .context("missing train")?
                .remove("gate");
        }
        // Other marks may use these names for unrelated extensions.
        let v = value["v"].as_u64();
        let scoped = matches!(v, Some(scoped::TRAIN | scoped::ONE));
        if scoped {
            scoped::check_names(&value["land"])?;
        } else {
            value["land"]
                .as_object_mut()
                .context("missing train")?
                .remove("mode");
        }
        if v != Some(5) {
            let land = value["land"].as_object_mut().context("missing train")?;
            for key in ["rules_rev", "hold_labels"] {
                land.remove(key);
            }
            if !scoped {
                land.remove("repo");
            }
            for member in land
                .get_mut("members")
                .and_then(Value::as_array_mut)
                .context("missing members")?
            {
                let fields = member.as_object_mut().context("missing member")?;
                if !scoped {
                    fields.remove("issue");
                }
                fields.remove("judged");
            }
        }
        let train: Self = serde_json::from_value(value)?;
        let land = &train.land;
        let mut prs = BTreeSet::new();
        let mut merges = BTreeSet::new();
        ensure!(
            land.members.iter().all(|m| merges.insert(&m.merge)),
            "duplicate train merge"
        );
        ensure!(
            land.members.len() >= minimum && land.members.iter().all(|m| prs.insert(m.pr)),
            "a train needs at least {minimum} pull requests and no repeats"
        );
        ensure!(
            land.members.last().is_some_and(|m| m.merge == land.tip),
            "wrong train tip"
        );
        if train.v == 5 {
            train.check_flow()?;
        } else if scoped {
            train.check_scope()?;
        } else {
            ensure!(
                land.evidence
                    .hub
                    .iter()
                    .any(|b| b.stream == "EVT" && b.subject == "evt.roles.receipt"),
                "the train binds no receipt events"
            );
        }
        if let Some(gate) = &land.gate {
            train.check_gate(gate)?;
        }
        Ok(train)
    }

    pub(crate) fn visit_bound(&self) -> Result<&Bound> {
        let mut bounds = self
            .land
            .evidence
            .hub
            .iter()
            .filter(|b| b.stream == "EVT" && b.subject == "evt.forge.pr");
        let bound = bounds.next().context("train lacks the Forge event bound")?;
        ensure!(bounds.next().is_none(), "ambiguous Forge event bound");
        Ok(bound)
    }

    // The accepted mark is all renewal may have. Never combine places from
    // different histories or accept a place beyond the saved subject bound.
    fn check_gate(&self, gate: &[GatePass]) -> Result<()> {
        let created = self.visit_bound()?.created;
        let events = self.land.evidence.hub.iter().filter(|b| b.stream == "EVT");
        let (mut builds, mut verdicts) = (0, 0);
        for bound in events {
            ensure!(bound.created == created, "different event streams");
            match bound.subject.as_str() {
                "evt.builder.built" => builds = builds.max(bound.after),
                "evt.tester.verdict" => verdicts = verdicts.max(bound.after),
                _ => {}
            }
        }
        let mut pairs = BTreeSet::new();
        let mut places = BTreeSet::new();
        for pass in gate {
            ensure!(
                pairs.insert((&pass.unit, &pass.platform)),
                "duplicate train target"
            );
            ensure!(
                pass.build < pass.verdict
                    && places.insert(pass.build)
                    && places.insert(pass.verdict),
                "repeated or unordered gate evidence"
            );
            ensure!(
                pass.build <= builds && pass.verdict <= verdicts,
                "unbound gate evidence"
            );
        }
        Ok(())
    }

    pub(crate) fn steps(&self) -> impl Iterator<Item = (&str, &Member)> {
        std::iter::once(self.land.base.as_str())
            .chain(self.land.members.iter().map(|m| m.merge.as_str()))
            .zip(&self.land.members)
    }
}
