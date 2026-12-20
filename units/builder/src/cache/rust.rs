//! Rustc's wrapper interface keeps the work tree and final link private.
//! The builder's sccache daemon owns the shared store, outside writable
//! step roots. Its Rust key covers rustc, the target, crate sources and
//! dependency artifacts, --cfg features, codegen flags and environment.
use sha2::{Digest, Sha256};
use std::path::Path;

pub fn wrapper(
    root: &Path,
    program: &Path,
    compiler: &str,
    platform: &str,
) -> Vec<(String, String)> {
    let namespace = Sha256::digest(format!("{platform}\0{compiler}"));
    let dir = root.join("sccache").join(hex::encode(namespace));
    vec![
        ("RUSTC_WRAPPER".into(), program.display().to_string()),
        ("SCCACHE_DIR".into(), dir.display().to_string()),
        (
            "SCCACHE_SERVER_UDS".into(),
            dir.join("socket").display().to_string(),
        ),
    ]
}

// A server must already be serving this toolchain. Never rely on
// sccache's implicit daemon start inside the offline step profile.
pub fn running(env: &[(String, String)]) -> bool {
    env.iter()
        .find(|(k, _)| k == "SCCACHE_SERVER_UDS")
        .is_some_and(|(_, path)| std::os::unix::net::UnixStream::connect(path).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trees_share_a_namespace_only_with_the_same_toolchain_and_platform() {
        let key = |c, p| {
            wrapper(Path::new("root"), Path::new("sccache"), c, p)[1]
                .1
                .clone()
        };
        assert_eq!(key("stable", "linux"), key("stable", "linux"));
        assert_ne!(key("stable", "linux"), key("next", "linux"));
        assert_ne!(key("stable", "linux"), key("stable", "macos"));
    }
}
