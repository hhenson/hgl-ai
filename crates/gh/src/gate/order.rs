//! The approved order shared by landing and gate projection. The train
//! owns edits and pruning under the landing and gate leases.
use hgl_ai_bus::Bus;

use crate::{Error, Result};

pub(crate) struct Preference {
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
        Ok(Self { prs, revision })
    }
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
