//! The size of each unit's bucket against its limits, at most once an hour (hgl-ai#8073,
//! `contracts/README.md`, "The size of a bucket"). The hub's own state of the stream has
//! the figures, so no document of a unit is read for them.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::testing::layout::Layout;
use hgl_ai_kit::{Hub, HubError, StreamState};
use serde_json::json;

use crate::ledger::Ledger;
use crate::readers::DEPLOY_PREFIX;
use crate::rules::Rules;
use crate::schema;
use crate::stall::Stall;

pub(crate) const PREFIX: &str = "bucket-size:";

/// The least time from the end of one read to the start of the next.
const EVERY: TimeDelta = TimeDelta::hours(1);

/// How long the hub has for each request. They go one after another.
const WAIT: Duration = Duration::from_secs(2);

const GB: u64 = 1_000_000_000;

/// The units of this program's layout, and whether each has a bucket: a command unit, which
/// has no identity, has none.
pub(crate) static LAYOUT: LazyLock<BTreeMap<String, bool>> = LazyLock::new(|| {
    let units = Layout::built().map(|l| l.units).unwrap_or_default();
    let units = units.into_iter();
    units.map(|u| (u.unit, u.identity.is_some())).collect()
});

/// What one read brought.
#[derive(Debug, Clone, Default)]
pub struct Sizes {
    /// When it ended.
    pub(crate) at: DateTime<Utc>,
    read: BTreeMap<String, StreamState>,
    /// What could not be read, and why: a bucket, or a report that names units.
    unknown: BTreeMap<String, String>,
}

impl Sizes {
    pub(crate) fn incomplete(&self) -> Option<String> {
        (!self.unknown.is_empty()).then(|| {
            let rows = self.unknown.iter().map(|(of, why)| format!("{of}: {why}"));
            let rows = rows.collect::<Vec<_>>().join("; ");
            format!("could not read the size of each bucket: {rows}")
        })
    }

    /// Whether the absence of this incident is known: only a read of its bucket ends it.
    pub(crate) fn reconciles(&self, key: &str) -> bool {
        unit_of(key).is_some_and(|unit| self.read.contains_key(unit))
    }
}

fn unit_of(key: &str) -> Option<&str> {
    let (unit, _) = key.strip_prefix(PREFIX)?.split_once(':')?;
    Some(unit)
}

/// Whether the buckets may be read again. A last time that is far ahead is of a clock that
/// was put back, and holds nothing up.
pub(crate) fn due(last: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    last.is_none_or(|last| (now - last).abs() >= EVERY)
}

async fn within<T>(asked: impl Future<Output = Result<T, HubError>>) -> Result<T, String> {
    match tokio::time::timeout(WAIT, asked).await {
        Ok(answer) => answer.map_err(|e| e.to_string()),
        Err(_) => Err(format!("no answer in {WAIT:?}")),
    }
}

/// Read the bucket of each unit that a host's deployment report has as installed, and of
/// each that has an incident, so that a report that is gone ends none.
pub(crate) async fn read(hub: &dyn Hub, ledger: &Ledger) -> Sizes {
    let mut sizes = Sizes::default();
    let mut units: BTreeSet<String> = ledger
        .active
        .keys()
        .filter_map(|key| unit_of(key))
        .map(str::to_owned)
        .collect();
    let reports = within(hub.doc_keys(DEPLOY_PREFIX)).await;
    let reports = reports.unwrap_or_else(|why| {
        sizes.unknown.insert(DEPLOY_PREFIX.to_owned(), why);
        Vec::new()
    });
    for key in reports {
        match within(hub.doc_get(&key)).await {
            Ok(Some(doc)) if schema::accepts("doc.deploy.host.v1", &doc.value) => {
                let rows = doc.value["units"].as_object().into_iter().flatten();
                let installed = rows.filter(|(_, row)| row["installed"].is_string());
                units.extend(installed.map(|(unit, _)| unit.clone()));
            }
            Ok(Some(_)) => {
                let why = "expected doc.deploy.host.v1".to_owned();
                sizes.unknown.insert(key, why);
            }
            Ok(None) => {}
            Err(why) => {
                sizes.unknown.insert(key, why);
            }
        }
    }
    for unit in units {
        let known = LAYOUT.get(&unit).copied();
        if known == Some(false) {
            continue;
        }
        // `alive.v1` gives the right to the state of each unit's bucket.
        let of = format!("doc.{unit}.alive.>");
        let asked = async {
            match hub.stream_state(&of).await {
                // A command unit that the layout does not name, such as a seat adaptor, has
                // no bucket, and so nobody has a right to one.
                Err(HubError::Denied { .. }) if known.is_none() => Ok(None),
                answer => answer.map(Some),
            }
        };
        match within(asked).await {
            Ok(Some(state)) => {
                sizes.read.insert(unit, state);
            }
            Ok(None) => tracing::info!(%unit, "no right to a bucket of this unit: not watched"),
            Err(why) => {
                sizes.unknown.insert(format!("KV_doc_{unit}"), why);
            }
        }
    }
    if let Some(why) = sizes.incomplete() {
        tracing::warn!("{why}");
    }
    sizes.at = hub.clock().now();
    sizes
}

/// A stall for each limit that a bucket is past.
pub(crate) fn evaluate(sizes: &Sizes, rules: &Rules, ledger: &Ledger) -> Vec<Stall> {
    let limits = &rules.stall_limits;
    let mut stalls = Vec::new();
    for (unit, state) in &sizes.read {
        let (keys, gb) = (limits.bucket_keys(unit), limits.bucket_gb(unit));
        let size = state.bytes as f64 / GB as f64;
        let past = [
            (
                state.keys > keys,
                json!({ "name": "bucket_keys", "keys": keys }),
                format!("{} keys, more than its limit of {keys}", state.keys),
            ),
            (
                state.bytes > gb * GB,
                json!({ "name": "bucket_gb", "gb": gb }),
                format!("{size:.3} GB, more than its limit of {gb} GB"),
            ),
        ];
        for (_, limit, text) in past.into_iter().filter(|(is, ..)| *is) {
            let key = format!("{PREFIX}{unit}:{}", limit["name"].as_str().unwrap());
            // The incident began when the ledger first had it.
            let active = ledger.active.get(&key);
            let since = active.map_or_else(|| utc_stamp(sizes.at), |f| f.since.clone());
            let summary = format!(
                "the bucket of {unit} has {text}, since {since}; \
                 where to look: the sweep's count of its keys by family"
            );
            let body = json!({
                "kind": "bucket_size",
                "unit": unit,
                "keys": state.keys,
                "messages": state.messages,
                "bytes": state.bytes,
                "since": since,
                "limit": limit,
            });
            stalls.push(Stall {
                repeat_every: Some(limits.bucket_alert_every()),
                ..Stall::simple(key, None, body, summary)
            });
        }
    }
    stalls
}

#[cfg(test)]
mod tests;
