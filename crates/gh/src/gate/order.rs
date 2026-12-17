//! The approved order shared by landing and gate projection. The train
//! owns edits and pruning under the landing and gate leases.
use hgl_ai_bus::Bus;

use crate::{Error, Result};

#[derive(Default, PartialEq, Eq)]
pub(crate) struct Preference {
    pub train_revision: u64,
    train: TrainOrder,
    pub prs: Vec<u64>,
    pub revision: u64,
}

impl Preference {
    pub async fn read(bus: &Bus, repo: &str) -> Result<Self> {
        hgl_ai_proto::build::check_repo(repo)?;
        let (entry, revision) = bus.state_last(&format!("train.order.{repo}")).await?;
        let prs = entry
            .map(|e| parse_order(&e.value))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            prs,
            revision,
            ..Self::default()
        })
    }

    /// The legacy train has already applied the preference to its movable
    /// suffix. Preserve its admitted prefix at the exact heads it recorded.
    pub async fn for_gate(bus: &Bus, repo: &str, train: bool) -> Result<Self> {
        let key = hgl_ai_bus::QueueWrite::key(repo);
        let (pending, revision_before) = bus.state_last(&key).await?;
        if pending.is_some() {
            return Err(Error::Locked(format!("{repo}: train update in progress")));
        }
        let mut order = Self::read(bus, repo).await?;
        if train {
            let (mut entry, mut revision) = bus.state_last(&crate::lock::train_key(repo)).await?;
            // A tombstone in the fenced store supersedes the console mirror.
            if revision == 0 {
                (entry, revision) = bus.state_last(&format!("train.{repo}")).await?;
            }
            if let Some(entry) = entry {
                order.train = serde_json::from_str(&entry.value)
                    .map_err(|_| Error::Invalid("unreadable train order".into()))?;
            }
            order.train_revision = revision;
        }
        if bus.state_last(&key).await?.1 != revision_before {
            return Err(Error::Locked(format!(
                "{repo}: train changed during order read"
            )));
        }
        Ok(order)
    }

    pub fn priority(&self, pr: u64, head: &str) -> (usize, usize) {
        let car = self
            .train
            .cars
            .iter()
            .position(|c| c.pr == pr && c.head == head);
        (car.unwrap_or(usize::MAX), priority(&self.prs, pr))
    }

    pub fn dropped(&self, pr: u64, head: &str) -> bool {
        !self.train.cars.iter().any(|c| c.pr == pr && c.head == head)
            && self
                .train
                .left
                .iter()
                .rev()
                .find(|d| d.pr == pr)
                .is_some_and(|d| {
                    // Headless legacy departures provide no evidence about this tip.
                    d.why == "dropped"
                        && d.dropped_head
                            .as_deref()
                            .or(d.contaminated_head.as_deref())
                            .is_some_and(|h| h == head)
                })
    }

    /// An admitted car has a specific predecessor. Before admission, the
    /// caller must establish the dependency from the current pull's ancestry.
    pub(crate) fn permits_predecessor(&self, pr: u64, head: &str, prior: u64, base: &str) -> bool {
        if self.dropped(prior, base) {
            return false;
        }
        let cars = &self.train.cars;
        match cars.iter().position(|c| c.pr == pr && c.head == head) {
            None => true,
            Some(0) => false,
            Some(index) => cars[index - 1].pr == prior && cars[index - 1].head == base,
        }
    }
}

// Read only the durable fields needed by gate admission. The train owns
// decisions about which builds and operations fix the front in place.
#[derive(Default, PartialEq, Eq, serde::Deserialize)]
struct TrainOrder {
    cars: Vec<Pin>,
    left: Vec<Departure>,
}

#[derive(PartialEq, Eq, serde::Deserialize)]
struct Pin {
    pr: u64,
    head: String,
}

#[derive(PartialEq, Eq, serde::Deserialize)]
struct Departure {
    pr: u64,
    why: String,
    dropped_head: Option<String>,
    contaminated_head: Option<String>,
}

pub(crate) fn priority(order: &[u64], pr: u64) -> usize {
    order.iter().position(|n| *n == pr).unwrap_or(usize::MAX)
}

pub(crate) fn parse_order(value: &str) -> Result<Vec<u64>> {
    let mut order = Vec::new();
    for word in value.split_whitespace() {
        let number = word
            .parse::<u64>()
            .map_err(|_| Error::Invalid("invalid train order".into()))?;
        if number == 0 || order.contains(&number) {
            return Err(Error::Invalid("invalid train order".into()));
        }
        order.push(number);
    }
    Ok(order)
}
