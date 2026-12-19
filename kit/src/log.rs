//! The one log set-up of every unit, v2's (`crates/hgl-ai/src/main.rs`): `tracing` to
//! standard error, with the filter from `HGL_AI_LOG`.

/// The variable that sets the filter, as `EnvFilter` reads it.
pub const HGL_AI_LOG: &str = "HGL_AI_LOG";

/// Set up the log of this process once: `HGL_AI_LOG`, else `default` (such as `warn`).
/// A second call leaves the first in place.
pub fn init(default: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_env(HGL_AI_LOG)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .try_init();
}
