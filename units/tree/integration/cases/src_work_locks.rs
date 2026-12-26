#[cfg(all(test, feature = "integration", target_os = "macos"))]
mod integration {
    use super::*;

    #[test]
    fn an_extended_acl_on_either_lock_directory_is_refused() {
        for name in ["clones", "clones/.locks"] {
            let d = tempfile::tempdir().unwrap();
            ensure(d.path()).unwrap();
            let dir = d.path().join(name);
            let status = std::process::Command::new("chmod")
                .args(["+a", "everyone allow readattr"])
                .arg(&dir)
                .status()
                .unwrap();
            assert!(status.success());
            let error = ensure(d.path()).unwrap_err();
            assert!(error.to_string().contains("has an extended ACL"), "{error}");
        }
    }
}
