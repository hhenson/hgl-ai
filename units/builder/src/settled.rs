//! The local record of a prepared step: a line end once the step is admitted, then its
//! outcome. Only a complete outcome counts.
use crate::build::BuildStatus;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(crate) struct Outcome {
    pub(crate) status: BuildStatus,
    pub(crate) code: Option<i32>,
}

pub(crate) const ADMITTED: &[u8] = b"\n";

/// Read a record that no owner holds any more. Without a complete outcome the work was
/// interrupted, also where only the write of the outcome was.
pub(crate) fn decode(record: &[u8]) -> Result<Outcome> {
    ensure!(!record.is_empty(), "unknown build");
    let outcome = record
        .strip_prefix(ADMITTED)
        .context("invalid build result")?;
    match serde_json::from_slice(outcome) {
        Err(e) if e.is_eof() => Ok(Outcome {
            status: BuildStatus::Stopped,
            code: None,
        }),
        outcome => outcome.context("invalid build result"),
    }
}

#[cfg(test)]
#[test]
fn a_partial_record_is_an_interrupted_build() {
    for (status, code) in [
        (BuildStatus::Pass, Some(0)),
        (BuildStatus::Fail, Some(-1073741510)),
        (BuildStatus::Stopped, None),
    ] {
        let mut record = ADMITTED.to_vec();
        record.extend(serde_json::to_vec(&Outcome { status, code }).unwrap());
        for len in 1..record.len() {
            let partial = decode(&record[..len]).unwrap();
            assert_eq!(partial.status, BuildStatus::Stopped, "{len}");
            assert_eq!(partial.code, None);
        }
        let whole = decode(&record).unwrap();
        assert_eq!((whole.status, whole.code), (status, code));
    }
    for invalid in [&b""[..], b"\n\0\0", br#"{"status":"pass","code":0}"#] {
        assert!(decode(invalid).is_err());
    }
}
