//! A legacy Idle value may fill the broker limit without a CAS header.
//! Keep the entire stop in one revision. Admission still measures plain JSON.
use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_proto::host::{DEPLOY_HISTORY_FULL, DeployRecord, DeployState, deploy_stop_id};

use crate::{MAX_VALUE_BYTES, Result, nats};

// A 20-digit expected revision needs a full 71 bytes on the first CAS.
// Compact JSON contains no raw control bytes. Its bytes are base-224 digits
// offset by 32. Since 224^64 < 256^63, each 64-byte block always fits in
// 63 bytes, independent of the contents or compressibility of the history.
// Pack just the first 32 KiB. The 511 bytes saved after the format tag cover
// the header and all added stop fields even from the positional Idle form.
const CAS_HEADER: usize = 71;
const BLOCKS: usize = 512;

// Fixed-width big-endian radix conversion. Both alphabets end at byte 255.
fn convert<const N: usize>(src: &[u8], from: u16, to: u16) -> Option<[u8; N]> {
    let mut digits = [0u8; N];
    for &byte in src {
        let mut carry = u16::from(byte).checked_sub(256 - from)?;
        for digit in digits.iter_mut().rev() {
            carry += u16::from(*digit) * from;
            *digit = (carry % to) as u8;
            carry /= to;
        }
        if carry != 0 {
            return None;
        }
    }
    Some(digits.map(|digit| digit + (256 - to) as u8))
}

fn capacity_stop(record: &DeployRecord) -> bool {
    record.state == DeployState::Broken && record.reason.as_deref() == Some(DEPLOY_HISTORY_FULL)
}

pub(super) fn encode(record: &DeployRecord) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(record).map_err(|e| nats("encoding deploy record", e))?;
    if json.len() <= MAX_VALUE_BYTES - CAS_HEADER || !capacity_stop(record) {
        return Ok(json);
    }
    let (prefix, tail) = json.split_at(64 * BLOCKS);
    let mut bytes = Vec::with_capacity(json.len() - BLOCKS + 1);
    bytes.push(b'J');
    for block in prefix.as_chunks::<64>().0 {
        let packed = convert::<63>(block, 224, 256)
            .ok_or_else(|| nats("encoding capacity stop", "invalid compact JSON"))?;
        bytes.extend(packed);
    }
    bytes.extend_from_slice(tail);
    Ok(bytes)
}

// Earlier capacity stops encoded timestamps and the alert state separately.
const BIAS: i64 = 1 << 47;

#[derive(serde::Deserialize)]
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

pub(super) fn decode(bytes: &[u8]) -> Option<DeployRecord> {
    if let Some(rest) = bytes.strip_prefix(b"J") {
        let (prefix, tail) = rest.split_at_checked(63 * BLOCKS)?;
        let mut json = Vec::with_capacity(rest.len() + BLOCKS);
        for block in prefix.as_chunks::<63>().0 {
            json.extend(convert::<64>(block, 256, 224)?);
        }
        json.extend_from_slice(tail);
        return serde_json::from_slice(&json).ok().filter(capacity_stop);
    }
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
    fn every_compact_json_block_fits_and_invalid_packed_data_is_refused() {
        for block in [
            [32; 64],
            [255; 64],
            std::array::from_fn(|i| 32 + (i * 71 % 224) as u8),
        ] {
            let packed = convert::<63>(&block, 224, 256).unwrap();
            assert_eq!(convert::<64>(&packed, 256, 224), Some(block));
        }
        assert!(convert::<63>(&[31; 64], 224, 256).is_none());
        assert!(convert::<64>(&[255; 63], 256, 224).is_none());
        assert!(decode(b"J").is_none());
        assert!(decode(br#"{"broken_full":[null]}"#).is_none());
    }

    #[test]
    fn a_headerless_positional_record_funds_the_stop_and_widest_cas() {
        let header = format!(
            "NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: {}\r\n\r\n",
            u64::MAX
        );
        assert_eq!(header.len(), CAS_HEADER);
        let previous = br#"["sha","","idle",null,null,{"failure":""},{},0,"old",["other"],null]"#;
        let mut stop = decode(previous).unwrap();
        let reason = stop.failed.get_mut("failure").unwrap();
        // Include multibyte characters and escaped controls across block boundaries.
        *reason = "é•\n".repeat(60_000);
        let room =
            MAX_VALUE_BYTES - previous.len() - (serde_json::to_vec(reason).unwrap().len() - 2);
        reason.push_str(&"x".repeat(room));
        stop.unconfirmed.insert(stop.pending.take().unwrap());
        stop.last_round = "20261205T041100Z".into();
        stop.state = DeployState::Broken;
        stop.since_us = i64::MIN;
        stop.reason = Some(DEPLOY_HISTORY_FULL.into());
        let id = deploy_stop_id(stop.since_us, DEPLOY_HISTORY_FULL);
        stop.pending = Some(id.clone());
        let check = |record: &DeployRecord| {
            let raw = encode(record).unwrap();
            assert_eq!(raw[0], b'J');
            assert!(raw.len() + header.len() <= MAX_VALUE_BYTES);
            assert!(decode(&raw).as_ref() == Some(record));
        };
        check(&stop);
        stop.pending = None;
        check(&stop);
        stop.unconfirmed.insert(id);
        check(&stop);
    }

    #[test]
    fn earlier_capacity_stops_remain_readable() {
        let mut bytes = vec![b'P'];
        bytes.extend(0i64.to_be_bytes());
        bytes.extend(&BIAS.to_be_bytes()[2..]);
        bytes.extend(br#"null{}[]"#);
        let id = deploy_stop_id(0, DEPLOY_HISTORY_FULL);
        let mut stop = DeployRecord {
            last_round: "19700101T000000Z".into(),
            state: DeployState::Broken,
            reason: Some(DEPLOY_HISTORY_FULL.into()),
            pending: Some(id.clone()),
            ..Default::default()
        };
        assert_eq!(decode(&bytes), Some(stop.clone()));
        stop.pending = None;
        bytes[0] = b'C';
        assert_eq!(decode(&bytes), Some(stop.clone()));
        stop.unconfirmed.insert(id);
        bytes[0] = b'U';
        assert_eq!(decode(&bytes), Some(stop));
        for len in 0..bytes.len() {
            assert!(decode(&bytes[..len]).is_none());
        }
    }
}
