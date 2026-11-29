//! Label hgl-ai pull requests when an authenticated Ready comment stands at their head.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize};

use crate::exec::Gh;
use crate::lock::{LandLock, holder};
use crate::table::{PrInfo, parse_time};
use crate::{Error, Result, Settings, invalid, tier};

const KEY: &str = "coord.tiers";
const LOCK: &str = "lock.coord.tiers";

#[derive(PartialEq, Eq, Deserialize, Serialize)]
struct Ready {
    head: String,
    at: DateTime<Utc>,
}

impl Ready {
    fn at(pr: &PrInfo) -> Option<Self> {
        if pr.row.repo != tier::LANDING_REPO
            || pr.row.number == 0
            || pr.row.draft
            || pr.base != "main"
            || hgl_ai_proto::check_head(&pr.row.head).is_err()
        {
            return None;
        }
        Some(Self {
            head: pr.row.head.clone(),
            at: parse_time(pr.ready_at.as_deref()?)?,
        })
    }
}

pub(super) async fn round<G: Gh>(gh: &G, s: &Settings, b: &Bus, infos: &[PrInfo]) -> Result<()> {
    let ready: Vec<_> = infos
        .iter()
        .filter_map(|pr| Some((pr, Ready::at(pr)?)))
        .collect();
    if ready.is_empty() {
        return Ok(());
    }
    let lock =
        match LandLock::acquire_named(b, LOCK, &holder(s, "Ready tiers"), Duration::ZERO).await {
            Ok(lock) => lock,
            Err(Error::Locked(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
    let result = apply(gh, s, b, &lock, ready).await;
    lock.release().await;
    result
}

async fn apply<G: Gh>(
    gh: &G,
    s: &Settings,
    b: &Bus,
    lock: &LandLock,
    ready: Vec<(&PrInfo, Ready)>,
) -> Result<()> {
    let (applied, revision): (BTreeMap<u64, Ready>, _) = match b.state_get(KEY).await? {
        Some(entry) => (
            serde_json::from_str(&entry.value).map_err(|_| invalid("invalid Ready tier record"))?,
            entry.revision,
        ),
        None => (BTreeMap::new(), 0),
    };
    let mut completed = BTreeMap::new();
    let mut failure = None;
    for (pr, mark) in ready {
        let number = pr.row.number;
        if applied.get(&number) == Some(&mark) {
            completed.insert(number, mark);
            continue;
        }
        match tier::label_ready(gh, s, b, lock, pr).await {
            Ok(true) => {
                completed.insert(number, mark);
            }
            Ok(false) => {}
            Err(
                e @ (Error::RateLimited(_)
                | Error::Held { .. }
                | Error::LeaseLost(_)
                | Error::Bus(_)),
            ) => {
                return Err(e);
            }
            Err(e) => {
                tracing::warn!(pr = number, "{e}");
                failure.get_or_insert(e);
            }
        }
    }
    // Avoid a state write on every unchanged round. Entries that no longer stand
    // are pruned so the record stays bounded by the coordinator's PR batch.
    if completed != applied {
        let value = serde_json::to_string(&completed).expect("Ready tier record encodes");
        lock.confirm("recording Ready review tiers").await?;
        b.state_update(KEY, &value, revision).await?;
    }
    failure.map_or(Ok(()), Err)
}
