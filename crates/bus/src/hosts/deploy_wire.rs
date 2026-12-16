//! The old Idle revision can fill the entire broker payload. For a capacity
//! stop, encode the fixed state and reason as one tag and omit the cleared
//! transaction fields. This saves a fixed amount even with one huge reason.
//! Admission continues to measure the expanded record.
use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_proto::host::{DEPLOY_HISTORY_FULL, DeployRecord, DeployState, deploy_stop_id};

use crate::{Result, nats};

// The smallest Idle object has 70 bytes of framing. Serde also accepts a
// positional record with only 47. Reserve 19 for a wider CAS revision and
// 5 for moving an earlier pending ID from its own field to a nonempty set.
// That leaves 23: tag, i64 microseconds, 48-bit seconds and three adjacent
// JSON values (null{}[]). Even a single huge reason fits without compression.
// Protocol years 0000..9999 fit comfortably in biased 48-bit Unix seconds.
const BIAS: i64 = 1 << 47;

fn compact(
    record: &DeployRecord,
    seconds: i64,
    tag: u8,
    history: &BTreeSet<String>,
) -> Result<Vec<u8>> {
    let mut bytes = vec![tag];
    bytes.extend(record.since_us.to_be_bytes());
    bytes.extend(&(seconds + BIAS).to_be_bytes()[2..]);
    serde_json::to_writer(&mut bytes, &record.installed)
        .and_then(|_| serde_json::to_writer(&mut bytes, &record.failed))
        .and_then(|_| serde_json::to_writer(&mut bytes, history))
        .map_err(|e| nats("encoding capacity stop", e))?;
    Ok(bytes)
}

// Read the earlier stop form too, including alerts created with a clock
// sample different from the recorded start.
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
        if let Some(round) = hgl_ai_proto::parse_stamp(&record.last_round) {
            let id = deploy_stop_id(record.since_us, DEPLOY_HISTORY_FULL);
            let history = &record.unconfirmed;
            match &record.pending {
                Some(pending) if *pending == id => {
                    return compact(record, round.timestamp(), b'P', history);
                }
                None if history.contains(&id) => {
                    let mut old = history.clone();
                    old.remove(&id);
                    return compact(record, round.timestamp(), b'U', &old);
                }
                None => return compact(record, round.timestamp(), b'C', history),
                Some(_) => {}
            }
        }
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
    if let [tag @ (b'P' | b'C' | b'U'), rest @ ..] = bytes {
        let since_us = i64::from_be_bytes(rest.get(..8)?.try_into().ok()?);
        let mut stamp = [0; 8];
        stamp[2..].copy_from_slice(rest.get(8..14)?);
        let seconds = i64::from_be_bytes(stamp) - BIAS;
        let last_round = hgl_ai_proto::utc_stamp(chrono::DateTime::from_timestamp(seconds, 0)?);
        let mut json = serde_json::Deserializer::from_slice(&rest[14..]);
        use serde::Deserialize;
        let installed = Option::<String>::deserialize(&mut json).ok()?;
        let failed = BTreeMap::deserialize(&mut json).ok()?;
        let mut unconfirmed = BTreeSet::deserialize(&mut json).ok()?;
        json.end().ok()?;
        let id = deploy_stop_id(since_us, DEPLOY_HISTORY_FULL);
        if *tag == b'U' {
            unconfirmed.insert(id.clone());
        }
        let pending = (*tag == b'P').then_some(id);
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
        let shortest = br#"{"last_round":"","state":"idle","failed":{},"seconds":{},"since_us":0}"#;
        assert_eq!(decode(shortest).unwrap(), DeployRecord::default());
        let positional = br#"[null,"","idle",null,null,{},{},0,null,[],null]"#;
        assert_eq!(decode(positional).unwrap(), DeployRecord::default());
        let id = deploy_stop_id(i64::MIN, DEPLOY_HISTORY_FULL);
        let mut stop = DeployRecord {
            last_round: "20261205T041100Z".into(),
            since_us: i64::MIN,
            state: DeployState::Broken,
            reason: Some(DEPLOY_HISTORY_FULL.into()),
            pending: Some(id.clone()),
            ..Default::default()
        };
        let check = |stop: &DeployRecord| {
            let raw = encode(stop).unwrap();
            assert!(raw.len() + 19 + 5 <= positional.len());
            assert_eq!(decode(&raw).as_ref(), Some(stop));
        };
        check(&stop);
        stop.pending = None;
        check(&stop);
        stop.unconfirmed.insert(id);
        check(&stop);
        let previous = br#"["sha","","idle",null,null,{},{},0,"old",["other"],null]"#;
        let mut mixed = decode(previous).unwrap();
        mixed.unconfirmed.insert(mixed.pending.take().unwrap());
        mixed.last_round = "19691231T235959Z".into();
        mixed.state = DeployState::Broken;
        mixed.reason = Some(DEPLOY_HISTORY_FULL.into());
        mixed.pending = Some(deploy_stop_id(0, DEPLOY_HISTORY_FULL));
        let raw = encode(&mixed).unwrap();
        assert_eq!(raw.len() + 19, previous.len());
        assert_eq!(decode(&raw), Some(mixed));
        for len in 0..raw.len() {
            assert!(decode(&raw[..len]).is_none());
        }
        assert!(decode(br#"{"broken_full":[null]}"#).is_none());
    }
}
