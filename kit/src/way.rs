//! The way out's shapes, the same at every unit (design/v3/3-contracts.md, the way out):
//! the override (`contracts/common/override.v1`), its record
//! (`contracts/common/override-record.v1`) and a message set aside
//! (`contracts/common/aside.v1`); with the reply (`contracts/common/reply.v1`) and the
//! health and up bodies (`health.v1`, `up.v1`) that the kit serves.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::hub::{Message, Place};

/// The two ways that every service has.
pub const SKIP: &str = "skip";
pub const UNSKIP: &str = "unskip";

/// `req.<unit>.override`: one named item past one stall.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Override {
    pub way: String,
    /// Named exactly, as the operator read it: an id, a key, a pull request with its head.
    pub item: String,
    pub reason: String,
    /// The thread of the owner's direction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    /// The record's revision as the operator read it; `"none"`: there is no record yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// A value that the way writes, as the unit's contract says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Being done: the first write, which names the request.
    Working,
    Done,
    Refused,
}

/// `evt.<unit>.override`, and the unit's own copy in `doc.<unit>.override.<id>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// The id of the override request.
    pub request: String,
    /// Who asked: the request's sender.
    pub by: String,
    pub way: String,
    pub item: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    pub outcome: Outcome,
    /// Why it was refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// What it changed: each constraint or control set aside, or the record before and
    /// after.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub changed: Value,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `doc.<unit>.aside.<id>`: a message that the unit set aside, whole, with its place.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Aside {
    /// `{"env": ..., "body": ...}` as the hub held it.
    pub message: Value,
    pub subject: String,
    /// The place the hub gave it when it was first published.
    pub place: Place,
    /// What stopped the unit.
    pub stuck: String,
    /// The `skip` that set it aside.
    pub skip: String,
    /// The `unskip` that gave it again and was done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unskip: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Aside {
    pub fn message(&self) -> Result<Message, String> {
        let bytes = serde_json::to_vec(&self.message).map_err(|e| e.to_string())?;
        Message::decode(&bytes, self.place)
    }
}

/// What a unit's own way did.
#[derive(Debug, Clone, PartialEq)]
pub enum WayOutcome {
    Done { changed: Value },
    Refused(String),
}

/// A request's answer: the body of `contracts/common/reply.v1` is this with the id.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Accepted,
    Refused(String),
    Value(Value),
}

impl Reply {
    pub fn refused(why: impl Into<String>) -> Self {
        Self::Refused(why.into())
    }

    pub fn body(&self, id: &str) -> Value {
        match self {
            Self::Accepted => json!({ "id": id, "accepted": true }),
            Self::Refused(why) => json!({ "id": id, "refused": why }),
            Self::Value(v) => json!({ "id": id, "value": v }),
        }
    }

    /// Read a reply's body back.
    pub fn of(body: &Value) -> Option<Self> {
        if let Some(why) = body.get("refused").and_then(Value::as_str) {
            Some(Self::Refused(why.to_owned()))
        } else if let Some(v) = body.get("value") {
            Some(Self::Value(v.clone()))
        } else if body.get("accepted") == Some(&Value::Bool(true)) {
            Some(Self::Accepted)
        } else {
            None
        }
    }
}

/// One check of a unit's health.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Check {
    pub fn ok(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            ok: true,
            detail: None,
        }
    }

    pub fn failed(name: &str, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            ok: false,
            detail: Some(detail.into()),
        }
    }
}

/// `contracts/common/health.v1`.
pub fn health(version: &str, checks: &[Check]) -> Value {
    json!({ "version": version, "checks": checks })
}

/// `contracts/common/up.v1`.
pub fn up(version: &str, boot: &str) -> Value {
    json!({ "version": version, "boot": boot })
}

/// The boot of this host: Linux's boot id, macOS's boot time, else `unknown`. Read once,
/// as a service starts.
pub fn boot() -> String {
    host_boot().unwrap_or_else(|| "unknown".to_owned())
}

#[cfg(target_os = "linux")]
fn host_boot() -> Option<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(id.trim().to_owned())
}

#[cfg(target_os = "macos")]
fn host_boot() -> Option<String> {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = std::mem::size_of::<libc::timeval>();
    // SAFETY: the name is a C string and the buffer is a timeval of `size` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut tv).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then(|| format!("{}.{:06}", tv.tv_sec, tv.tv_usec))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn host_boot() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_read_back() {
        for r in [
            Reply::Accepted,
            Reply::refused("late"),
            Reply::Value(json!({ "n": 1 })),
        ] {
            let body = r.body("r1");
            assert_eq!(body["id"], "r1");
            assert_eq!(Reply::of(&body), Some(r));
        }
        assert_eq!(Reply::of(&json!({ "id": "r1" })), None);
    }

    #[test]
    fn an_override_keeps_what_it_does_not_know() {
        let o: Override = serde_json::from_value(json!({
            "way": "skip", "item": "m1", "reason": "stuck", "later": 1
        }))
        .unwrap();
        assert_eq!(serde_json::to_value(&o).unwrap()["later"], 1);
    }
}
