use std::path::PathBuf;

/// Use the reporter shipped with the tests when running from a pack.
pub fn binary() -> PathBuf {
    hgl_ai_kit::testing::contract::pack().map_or_else(
        || env!("CARGO_BIN_EXE_hgl-ai").into(),
        |pack| pack.join("bin/hgl-ai"),
    )
}
