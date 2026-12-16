//! An old Idle record may already fill the broker's payload including CAS
//! headers. Keep the operator-facing state and reasons in plain JSON. Only
//! the two unbounded collections need denser IDs to make room for a stop.
//! Distinct field names make a reader without this support fail closed.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hgl_ai_proto::host::DeployRecord;
use serde_json::Value;

use crate::{BusError, MAX_VALUE_BYTES, Result, nats};

const LIMIT: usize = MAX_VALUE_BYTES - 4096;

fn pack(id: &str) -> Result<String> {
    hgl_ai_proto::check_head(id)?;
    Ok(URL_SAFE_NO_PAD.encode(hex::decode(id).map_err(|e| nats("packing deploy ID", e))?))
}

fn unpack(id: &str) -> Option<String> {
    let bytes = URL_SAFE_NO_PAD.decode(id).ok()?;
    (bytes.len() == 20).then(|| hex::encode(bytes))
}

pub(super) fn encode(record: &DeployRecord) -> Result<Vec<u8>> {
    let plain = serde_json::to_vec(record).map_err(|e| nats("encoding deploy record", e))?;
    if plain.len() <= LIMIT {
        return Ok(plain);
    }
    let mut value = serde_json::to_value(record).map_err(|e| nats("packing deploy record", e))?;
    let fields = value.as_object_mut().expect("deploy record is an object");
    fields.remove("failed");
    fields.remove("unconfirmed");
    let mut failed = serde_json::Map::new();
    for (id, why) in &record.failed {
        failed.insert(pack(id)?, Value::String(why.clone()));
    }
    let unconfirmed = record
        .unconfirmed
        .iter()
        .map(|id| pack(id).map(Value::String))
        .collect::<Result<Vec<_>>>()?;
    fields.insert("failed_b64".into(), Value::Object(failed));
    fields.insert("unconfirmed_b64".into(), Value::Array(unconfirmed));
    let bytes = serde_json::to_vec(&value).map_err(|e| nats("packing deploy record", e))?;
    if bytes.len() > LIMIT {
        return Err(BusError::Nats(
            "deploy history exceeds reserved capacity".into(),
        ));
    }
    Ok(bytes)
}

pub(super) fn decode(bytes: &[u8]) -> Option<DeployRecord> {
    let mut value: Value = serde_json::from_slice(bytes).ok()?;
    let fields = value.as_object_mut()?;
    if fields.contains_key("failed_b64") || fields.contains_key("unconfirmed_b64") {
        if fields.contains_key("failed") || fields.contains_key("unconfirmed") {
            return None;
        }
        let Value::Object(packed) = fields.remove("failed_b64")? else {
            return None;
        };
        let mut failed = serde_json::Map::new();
        for (id, reason) in packed {
            failed.insert(unpack(&id)?, reason);
        }
        let ids = fields.remove("unconfirmed_b64")?;
        let unconfirmed = ids
            .as_array()?
            .iter()
            .map(|id| unpack(id.as_str()?).map(Value::String))
            .collect::<Option<Vec<_>>>()?;
        fields.insert("failed".into(), Value::Object(failed));
        fields.insert("unconfirmed".into(), Value::Array(unconfirmed));
    }
    serde_json::from_value(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_or_mixed_history_never_reads_as_empty() {
        let mut record = serde_json::to_value(DeployRecord::default()).unwrap();
        record["failed_b64"] = serde_json::json!({});
        record["unconfirmed_b64"] = serde_json::json!([]);
        let read = |v: &Value| decode(&serde_json::to_vec(v).unwrap());
        assert!(read(&record).is_none());
        record.as_object_mut().unwrap().remove("failed");
        record.as_object_mut().unwrap().remove("unconfirmed");
        assert_eq!(read(&record), Some(DeployRecord::default()));
        record["failed_b64"]["AA"] = "truncated ID".into();
        assert!(read(&record).is_none());
        record.as_object_mut().unwrap().remove("failed_b64");
        assert!(read(&record).is_none());
    }
}
