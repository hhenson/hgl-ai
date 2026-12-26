//! Validate bodies against the contract schemas embedded by the kit.

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use hgl_ai_kit::testing::schema::Schemas;
use serde_json::Value;

static SCHEMAS: LazyLock<Mutex<Schemas>> = LazyLock::new(|| Mutex::new(Schemas::built()));

pub fn accepts(id: &str, body: &Value) -> bool {
    let Some(owner) = id.split('.').nth(1) else {
        return false;
    };
    let path = PathBuf::from("contracts")
        .join(owner)
        .join(format!("{id}.schema.json"));
    SCHEMAS.lock().unwrap().validate(&path, body).is_empty()
}
