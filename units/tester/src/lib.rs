pub mod build;
pub mod cap;
pub mod client {
    pub mod summary;
}
pub mod config;
#[cfg(unix)]
pub mod container;
pub mod driver;
pub mod exec;
pub mod live;
#[cfg_attr(windows, path = "windows_lock.rs")]
pub mod lock;
pub mod log;
pub mod parse;
#[cfg(unix)]
pub mod procs;
pub mod recipe;
pub mod redact;
pub mod render;
pub mod selection;
pub mod store;
pub mod summary;
pub use build::ProtoError;
pub use hgl_ai_kit::clock::parse_stamp;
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
#[cfg(unix)]
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::{io, path::Path};
#[cfg(unix)]
const POLL: Duration = Duration::from_millis(50);
#[cfg(unix)]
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
mod admit;
mod asker;
pub mod cli;
#[cfg(test)]
#[path = "../tests/support/cut.rs"]
mod cut;
#[cfg(test)]
#[path = "../tests/support/examples.rs"]
mod examples;
pub mod flakes;
crate::integration_items! {
    #[cfg(all(test, feature = "integration"))]
    #[path = "../integration/live.rs"]
    mod integration;
}
pub mod lane;
mod plan;
mod reason;
mod report_text;
pub mod service;

include!("../../../ci/v3-unit.rs");
