//! Check consumed documents and outgoing requests against the embedded contracts.
use std::sync::{LazyLock, Mutex};

use hgl_ai_kit::testing::player::Contracts;
use serde_json::Value;

static CONTRACTS: LazyLock<Mutex<Contracts>> =
    LazyLock::new(|| Mutex::new(Contracts::built().expect("embedded contracts")));

pub fn accepts(id: &str, value: &Value) -> bool {
    let mut contracts = CONTRACTS.lock().expect("contract validator");
    let Some(path) = contracts.schema(id).map(std::path::Path::to_path_buf) else {
        return false;
    };
    contracts.schemas.validate(&path, value).is_empty()
}
