//! Rustc's wrapper interface keeps the work tree and final link private.
//! The builder's sccache daemon owns the shared store, outside writable
//! step roots. Its Rust key covers rustc, the target, crate sources and
//! dependency artifacts, --cfg features, codegen flags and environment.
use sha2::{Digest, Sha256};
use std::path::Path;

pub fn wrapper(program: &Path, compiler: &str, platform: &str) -> Vec<(String, String)> {
    let namespace = Sha256::digest(format!("{platform}\0{compiler}"));
    vec![
        ("RUSTC_WRAPPER".into(), program.display().to_string()),
        ("SCCACHE_CACHE_KEY_PREFIX".into(), hex::encode(namespace)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trees_share_a_namespace_only_with_the_same_toolchain_and_platform() {
        let key = |c, p| wrapper(Path::new("sccache"), c, p)[1].1.clone();
        assert_eq!(key("stable", "linux"), key("stable", "linux"));
        assert_ne!(key("stable", "linux"), key("next", "linux"));
        assert_ne!(key("stable", "linux"), key("stable", "macos"));
    }
}
