//! The old Idle revision can fill the entire broker payload. For a capacity
//! stop, encode the fixed state and reason as one tag and omit the cleared
//! transaction fields. This saves a fixed amount even with one huge reason.
//! Admission continues to measure the expanded record.
use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_proto::host::{DEPLOY_HISTORY_FULL, DeployRecord, DeployState};

use crate::{Result, nats};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stop {
    BrokenFull(
        Option<String>, // installed
        String,         // last round
        i64,            // since_us
        Option<String>, // pending alert
        BTreeMap<String, String>,
        BTreeSet<String>,
    ),
}

pub(super) fn encode(record: &DeployRecord) -> Result<Vec<u8>> {
    if record.state == DeployState::Broken
        && record.reason.as_deref() == Some(DEPLOY_HISTORY_FULL)
        && record.work.is_none()
        && record.prior.is_none()
        && record.seconds.is_empty()
    {
        serde_json::to_vec(&Stop::BrokenFull(
            record.installed.clone(),
            record.last_round.clone(),
            record.since_us,
            record.pending.clone(),
            record.failed.clone(),
            record.unconfirmed.clone(),
        ))
    } else {
        serde_json::to_vec(record)
    }
    .map_err(|e| nats("encoding deploy record", e))
}

pub(super) fn decode(bytes: &[u8]) -> Option<DeployRecord> {
    if let Ok(Stop::BrokenFull(installed, last_round, since_us, pending, failed, unconfirmed)) =
        serde_json::from_slice(bytes)
    {
        return Some(DeployRecord {
            installed,
            last_round,
            since_us,
            pending,
            failed,
            unconfirmed,
            state: DeployState::Broken,
            reason: Some(DEPLOY_HISTORY_FULL.into()),
            ..Default::default()
        });
    }
    serde_json::from_slice(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_the_shortest_legacy_envelope_funds_the_stop_and_widest_cas_header() {
        // Exclude installed and history contents, unchanged in both encodings.
        // Legacy unconfirmed was optional. Charge a full new alert even if
        // the old one also moved from pending to unconfirmed (+5 bytes).
        let shortest = br#"{"installed":null,"last_round":"","state":"idle","work":null,"prior":null,"failed":{},"seconds":{},"since_us":0,"pending":null,"reason":null}"#;
        let mut stop = DeployRecord {
            last_round: "20261205T041100Z".into(),
            since_us: i64::MIN,
            state: DeployState::Broken,
            reason: Some(DEPLOY_HISTORY_FULL.into()),
            pending: Some("b".repeat(40)),
            ..Default::default()
        };
        for _ in 0..2 {
            let raw = encode(&stop).unwrap();
            assert!(raw.len() + 5 + 19 <= shortest.len());
            assert_eq!(decode(&raw).as_ref(), Some(&stop));
            if let Some(id) = stop.pending.take() {
                stop.unconfirmed.insert(id);
            }
        }
        assert!(decode(br#"{"broken_full":[null]}"#).is_none());
    }
}
