pub mod build;
pub mod cache;
pub mod cap;
pub mod client {
    pub mod preflight;
    pub mod selection;
    pub mod summary;
}
pub mod config;
pub mod container;
pub mod driver;
mod durable;
#[cfg(test)]
#[path = "../tests/support/examples.rs"]
pub(crate) mod examples;
pub mod exec;
pub mod git;
pub mod lan;
pub mod live;
pub mod lock;
pub mod log;
pub mod parse;
pub mod placement;
pub mod procs;
#[cfg(all(test, feature = "integration"))]
#[path = "../tests/support/program.rs"]
mod program;
pub mod recipe;
pub mod render;
pub mod request;
pub mod selection;
pub mod store;
pub mod summary;
mod turn;
pub mod waits;
pub use build::ProtoError;
pub use hgl_ai_kit::clock::parse_stamp;
pub use hgl_ai_kit::redact;
pub use recipe::{Need, ParserKind, Recipe, RecipeError, Step, StepTrigger};
pub fn utc_now_stamp() -> String {
    hgl_ai_kit::clock::utc_stamp(chrono::Utc::now())
}
pub fn check_head(h: &str) -> Result<(), ProtoError> {
    if h.len() == 40 && h.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        Ok(())
    } else {
        Err(ProtoError::Head(h.into()))
    }
}
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::{io, path::Path};
const POLL: Duration = Duration::from_millis(50);
const SHELL_GRACE: Duration = Duration::from_secs(2);
#[cfg(target_os = "linux")]
const SMALL_READ: u64 = 64 << 10;
/// Read at most `limit` bytes of a file as text; a longer file is cut off, never buffered whole.
#[cfg(target_os = "linux")]
fn read_limited(path: impl AsRef<Path>, limit: u64) -> io::Result<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path)?
        .take(limit)
        .read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}
pub mod admit;
pub mod cli;
crate::integration_items! {
    #[cfg(all(test, feature = "integration"))]
    #[path = "../integration/engine/integration.rs"]
    mod integration;
}
pub mod lane;
#[cfg(test)]
#[path = "tests/local_tests.rs"]
mod local_tests;
pub mod pack;
pub mod service;
mod unit;

/// The builder's rights, with one identity or one for each host. The tests state which
/// and hold for the tree's rows either way (hgl-ai#2680).
#[cfg(test)]
fn rights(per_host: bool) -> serde_json::Value {
    let mut rights: serde_json::Value =
        toml::from_str(include_str!("../../../contracts/builder/hub.toml")).unwrap();
    rights["per_host"] = per_host.into();
    rights
}

include!("../../../ci/v3-unit.rs");
