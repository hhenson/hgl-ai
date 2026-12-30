// Builder service on Unix and recipe planning on every host.
pub mod build;
pub mod client {
    #[cfg(unix)]
    pub mod preflight;
    pub mod selection;
    #[cfg(unix)]
    pub mod summary;
}
pub mod config;
#[cfg(windows)]
pub mod waits;

pub(crate) fn digest(input: &[u8]) -> u64 {
    use sha2::{Digest, Sha256};
    u64::from_be_bytes(Sha256::digest(input)[..8].try_into().unwrap()) >> 1
}
mod history;
mod pieces;
pub mod powershell;
pub mod recipe;
#[cfg(windows)]
pub mod request;
#[cfg(any(windows, feature = "integration"))]
pub mod revision;
#[cfg(any(windows, test))]
mod settled;
mod step_width;
#[cfg(windows)]
mod unit;
#[cfg(windows)]
pub mod windows;
#[cfg(any(windows, test))]
pub mod windows_hub;
#[cfg(windows)]
#[path = "parse/xml.rs"]
mod xml;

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

#[cfg(unix)]
include!("lib.rs");
