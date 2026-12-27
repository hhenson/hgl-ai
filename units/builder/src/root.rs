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
pub mod powershell;
pub mod recipe;
#[cfg(any(windows, feature = "integration"))]
pub mod revision;
#[cfg(windows)]
pub mod windows;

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
