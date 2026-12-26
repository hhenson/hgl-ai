use std::path::PathBuf;

/// The built command: `bin/hgl-ai` beside the pack's `tests/`, else Cargo's. A pack
/// without it fails; it never falls back to the build that made it.
pub fn binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        return dir.parent().unwrap().join("bin/hgl-ai");
    }
    env!("CARGO_BIN_EXE_hgl-ai").into()
}
