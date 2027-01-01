#[cfg(feature = "integration")]
#[tokio::test]
async fn removal_records_the_whole_tree_result_or_refuses_with_its_error() {
    use std::{fs, path::Path};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::os::unix::fs::symlink(
        Path::new("tests/support/tree").canonicalize().unwrap(),
        root.join("tree"),
    )
    .unwrap();
    let worker = worker(&root).await;
    let (_, h) = crate::service::tests::hub();
    fs::write(
        root.join("list.json"),
        r#"[{"key":"host-a=demo=12","life":0}]"#,
    )
    .unwrap();
    let item = json!({"host":"host-a","id":"host-a=demo=12"});
    for (number, example) in [
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/removed-with-salvage.json"
        ),
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/removed-with-nothing-to-salvage.json"
        ),
        include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/in-use.json"),
        include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/already-gone.json"),
    ].into_iter().enumerate() {
        let ex: Value = serde_json::from_str(example).unwrap();
        fs::write(root.join("remove.json"), ex["result"].to_string()).unwrap();
        fs::write(root.join("remove.exit"), ex["exit"].to_string()).unwrap();
        let id = format!("override-{number}");
        let outcome = worker.remove_override(h.as_ref(), &item, &id).await;
        assert_eq!(
            fs::read_to_string(root.join("removed")).unwrap(),
            "host-a=demo=12 --salvage\n"
        );
        fs::remove_file(root.join("removed")).unwrap();
        if ex["exit"] == 0 {
            assert_eq!(outcome.unwrap().after.as_ref(), Some(&ex["result"]));
        } else {
            assert_eq!(outcome.unwrap_err().to_string(), ex["result"]["error"]);
        }
    }
    // Tree omits life for a damaged record. Salvage may still keep the
    // whole place, and a replay must return that same path by id.
    fs::write(root.join("life.json"), "{").unwrap();
    let kept = json!({"key":item["id"],"id":"damaged","kept":{"dir":"kept/demo-12"}});
    fs::write(root.join("remove.json"), kept.to_string()).unwrap();
    fs::write(root.join("remove.exit"), "0").unwrap();
    let salvage = || worker.remove_override(h.as_ref(), &item, "damaged");
    assert_eq!(salvage().await.unwrap().after, Some(kept.clone()));
    fs::write(root.join("remove.exit"), "2").unwrap();
    let args = ["--salvage".into(), "damaged".into()];
    let status = crate::cli::client(h.as_ref(), "status", &args, None)
        .await
        .unwrap();
    assert_eq!(status.value["answer"], kept);
    assert_eq!(salvage().await.unwrap().after, Some(kept));
    assert_eq!(
        fs::read_to_string(root.join("removed")).unwrap(),
        "host-a=demo=12 --salvage\n"
    );
    fs::remove_file(root.join("removed")).unwrap();
    for example in [
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/removed-by-its-opening.json"
        ),
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/gone-by-its-opening.json"
        ),
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/other-opening-after-a-later-life.json"
        ),
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/other-opening-after-a-reopening-by-hand.json"
        ),
        include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/in-use.json"),
        include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/not-on-forge.json"),
    ] {
        let ex: Value = serde_json::from_str(example).unwrap();
        fs::write(root.join("remove.json"), ex["result"].to_string()).unwrap();
        fs::write(root.join("remove.exit"), ex["exit"].to_string()).unwrap();
        let opening = "01kd9m2v7q4e8r5t6y1w3z0abc";
        let holds = || Ok(true);
        let outcome = (worker.lane).remove_opening("host-a=demo=12", opening, "end", holds);
        assert_eq!(
            fs::read_to_string(root.join("removed")).unwrap(),
            "host-a=demo=12\n"
        );
        fs::remove_file(root.join("removed")).unwrap();
        match ex["result"]["code"].as_str() {
            Some("in-use" | "not-on-forge") => {
                assert_eq!(outcome.unwrap_err().to_string(), ex["result"]["error"]);
            }
            Some("other-opening") => {
                assert_eq!(outcome.unwrap(), crate::lane::Removal::Other);
            }
            // A bridge that removed the place first also completed cleanup.
            _ => assert_eq!(outcome.unwrap(), crate::lane::Removal::Gone),
        }
    }
}

/// The calls that a tree gets for one list. `refuse` is its test for a call that it refuses.
#[cfg(feature = "integration")]
async fn calls_of_a_list(refuse: &str) -> String {
    use std::{fs, os::unix::fs::PermissionsExt as _};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let tree = root.join("tree");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\nif {refuse}; then echo usage >&2; exit 2; fi\n\
         echo '[{{\"host\":\"host-a\",\"key\":\"host-a=demo=12\",\"user\":{{\"kind\":\"build\",\"build\":\"20261218-163500-4c2a21\"}}}}]'\n",
        root.join("calls").display()
    );
    fs::write(&tree, script).unwrap();
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o755)).unwrap();
    let users = worker(&root).await.lane.build_users().unwrap();
    assert_eq!(users.len(), 1);
    fs::read_to_string(root.join("calls")).unwrap()
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn tree_is_asked_for_its_list_without_the_sizes() {
    assert_eq!(calls_of_a_list("false").await, "list --no-size --json\n");
}

/// hgl-ai#6569: tree is rolled on its own, so it can be from before the option.
#[cfg(feature = "integration")]
#[tokio::test]
async fn a_tree_without_the_option_for_no_sizes_is_asked_without_it() {
    assert_eq!(
        calls_of_a_list("[ \"$2\" = --no-size ]").await,
        "list --no-size --json\nlist --json\n"
    );
}
