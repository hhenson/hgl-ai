//! The contracts that this program was built with, checked by the kit
//! (`kit/src/testing/schema.rs`). A rejected body is never echoed.

use std::path::Path;
use std::sync::{LazyLock, Mutex, PoisonError};

use hgl_ai_kit::testing::schema::Schemas;
use serde_json::Value;

/// One for the process: it keeps each schema and pattern that it has read.
static SCHEMAS: LazyLock<Mutex<Schemas>> = LazyLock::new(|| Mutex::new(Schemas::built()));

/// Whether `value` passes the contract `id`, such as `evt.watcher.stall.v2`, whose second
/// token names the unit that owns it, or `alive.v1`, which is of none. An unknown contract
/// accepts nothing.
pub fn accepts(id: &str, value: &Value) -> bool {
    let unit = match id.split('.').collect::<Vec<_>>()[..] {
        [_, _] => "common",
        [_, unit, ..] => unit,
        _ => return false,
    };
    let file = format!("contracts/{unit}/{id}.schema.json");
    SCHEMAS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .validate(Path::new(&file), value)
        .is_empty()
}

/// The first of `ids` that `value` passes.
pub(crate) fn first<'a>(ids: &[&'a str], value: &Value) -> Option<&'a str> {
    ids.iter().copied().find(|id| accepts(id, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_contract_is_found_by_its_owner_and_an_unknown_one_accepts_nothing() {
        let beat = json!({
            "instance": "host-1:42", "lease": 1, "at": "20261220T115900Z",
            "schedules": 1, "armed": 1, "overdue": 0
        });
        assert!(accepts("doc.scheduler.heartbeat.v1", &beat));
        assert!(!accepts("doc.scheduler.heartbeat.v1", &json!({})));
        for unknown in ["doc.scheduler.heartbeat.v999", "heartbeat", ""] {
            assert!(!accepts(unknown, &beat), "{unknown}");
        }
    }
}
