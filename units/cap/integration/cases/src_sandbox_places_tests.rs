// It starts chmod, the only way here to give a directory an ACL.
#[cfg(all(feature = "integration", target_os = "macos"))]
#[test]
fn a_directory_that_an_acl_opens_to_others_is_left_out() {
    let tmp = tempfile::tempdir().unwrap();
    let places = tmp.path().canonicalize().unwrap().join("units");
    for dir in ["", "tree", "tree/bin", "roles", "roles/bin"] {
        make(&places.join(dir), 0o755);
    }
    let open = |dir: &Path| {
        let rule = "everyone allow add_file,add_subdirectory";
        let chmod = std::process::Command::new("/bin/chmod")
            .args(["+a", rule])
            .arg(dir)
            .status();
        assert!(chmod.unwrap().success());
    };
    assert_eq!(ids(&places).len(), 2);
    open(&places.join("tree/bin"));
    assert_eq!(ids(&places).len(), 1);
    open(&places.join("roles"));
    assert!(ids(&places).is_empty());
    open(&places);
    assert!(programs(&places).is_err());
}
